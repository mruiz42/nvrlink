//! Running nvrlink's own labels (#11): frame capture for a motion event, the detector thread
//! and the verdicts that come back.
//!
//! [`Labeler`] is owned by the app and driven from the UI thread. It holds the pure
//! [`Merger`] (which decides *when* a burst is wanted and what its verdict means) and does
//! the work the merger only asks for:
//!
//! 1. A burst captures up to [`LIVE_FRAMES`] frames of a camera, half a second apart, from a
//!    [`Tile`]: the one already on screen (a tap on its decoder, no copy), or, for a camera
//!    that isn't running, a headless sub-stream tile on the session's one connection that is
//!    stopped right after. A running tile with its pre-event ring on also lends the few
//!    frames from just before the event (negative `t_ms`).
//! 2. The frames become a [`Job`] for the single detector thread, through a queue of
//!    [`QUEUE`] jobs and [`QUEUE_BYTES`] bytes. A full queue answers at once with a failed
//!    verdict ("busy").
//! 3. The detector thread runs the shared check (`detect::run`: YOLOX, then the rules and the
//!    movement test) and reports back, with a picture of the best frame, through a channel
//!    the UI drains once per frame.
//!
//! Nothing here blocks the UI or a video pipeline: the UI thread only pushes into bounded
//! queues and reads a channel; capture runs on the tokio runtime; inference on its own
//! thread, under `catch_unwind`, with a deadline per job. Cancelling (sign-out, labels off,
//! a model change) sets a flag the capture and the detector check between frames; a
//! cancelled burst gets no verdict at all.

use std::collections::{HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use bc::bc_protocol::StreamKind;
use detect::{
    CheckConfig, CheckError, CheckFrame, CheckReport, Detector, Image, Interrupt, ModelSpec, Preset,
};
use video::{Frame, HwMode};

use crate::alerts::Edge;
use crate::evidence::{Evidence, PICTURE_MAX_W, Picture, picture_of};
use crate::labels::{Action, Merger, Verdict};
use crate::layout::ChannelKey;
use crate::pipeline::{self, HEADLESS_HANDLE_BASE, LiveOpts, Repaint, Source, Tile};
use crate::playback::Kind;
use crate::settings::{Alerts, Labels, Mode, Sensitivity};
use crate::streams::{Claim, Streams};

/// Jobs waiting for the detector.
const QUEUE: usize = 4;
/// Bytes of frames waiting for the detector (4 main-stream jobs would be more).
const QUEUE_BYTES: usize = 160_000_000;
/// A job's frames: at most this many and this many bytes. Over either, the oldest pre-event
/// frames go first, but never below [`MIN_JOB_FRAMES`] frames.
const JOB_FRAMES: usize = 8;
const JOB_BYTES: usize = 64_000_000;
const MIN_JOB_FRAMES: usize = 3;
/// Pre-event frames older than this when the capture starts are left out (the ring holds
/// stale frames while a stream stalls).
const PREROLL_MAX_AGE: Duration = Duration::from_secs(5);
/// A job not started this long after it was queued is dropped as "late".
const JOB_DEADLINE: Duration = Duration::from_secs(15);
/// Live frames per burst: the first one, then one per [`STEP`].
const LIVE_FRAMES: usize = 5;
const STEP: Duration = Duration::from_millis(500);
/// How long after the last wanted frame's time a capture still waits for it.
const GRACE: Duration = Duration::from_secs(1);
/// A capture that sees no frame at all in this time gives up ("no video").
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(6);
/// How often a capture looks at the tile's newest frame.
const POLL: Duration = Duration::from_millis(40);
/// Headless sub-stream fetches at once per device (recorders accept few streams).
const FETCHES_PER_DEVICE: usize = 2;
/// Detector panics in a row before the worker gives up and the model shows as failed.
const MAX_PANICS: u32 = 3;
/// Ids of headless tiles; far above the ids of real ones.
/// How long a new headless fetch waits for the camera's previous one to wind down.
const PREVIOUS_GONE: Duration = Duration::from_secs(3);

const HEADLESS_TILE_ID: u64 = 1 << 33;

/// Where a burst's frames come from.
pub enum FrameSource {
    /// A tile already running for the camera (visible, or hidden but not yet stopped).
    Tile(Arc<Tile>),
    /// Nothing runs for the camera: start a short sub-stream fetch with these options.
    Headless(LiveOpts),
}

/// A request to capture and judge one burst for `event` of camera `key`.
pub struct Burst {
    pub key: ChannelKey,
    pub event: u64,
    /// `None` when the camera has no video source at all (answered with a failed verdict).
    pub source: Option<FrameSource>,
    pub cfg: CheckConfig,
}

/// What the detector thread is doing, for Settings and for deciding the camera's mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunState {
    /// No model wanted (labels off, or the model isn't ready yet).
    Off,
    /// Checking and loading the model (0.1 to 0.4 s).
    Loading,
    /// Running; the average milliseconds per frame once known.
    Ready { ms_per_frame: Option<u32> },
    /// Couldn't load, or kept crashing.
    Failed(String),
}

/// A captured frame and its time in milliseconds from the start of the capture (negative
/// for a pre-event frame).
struct Shot {
    t_ms: i64,
    frame: Arc<Frame>,
}

/// One burst's frames on their way to the detector, oldest first.
struct Job {
    key: ChannelKey,
    event: u64,
    frames: Vec<Shot>,
    cfg: CheckConfig,
    cancel: Arc<AtomicBool>,
    /// When the capture began (the frames' `t_ms` count from it).
    began: Instant,
    deadline: Instant,
    /// For the log: where the frames came from.
    via: &'static str,
    /// A "Test now" check: reported as evidence only, never to the merger.
    test: bool,
}

impl Job {
    fn bytes(&self) -> usize {
        self.frames
            .iter()
            .map(|s| pipeline::frame_bytes(&s.frame))
            .sum()
    }
}

/// The detector thread's input: a bounded queue the UI side never waits on.
struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    /// Frame bytes of `jobs`.
    bytes: usize,
    closed: bool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(Queue::default()),
            wake: Condvar::new(),
        })
    }

    /// Queues `job`; gives it back (boxed: a job is large) if the queue is closed or full,
    /// by count or by bytes.
    fn push(&self, job: Job) -> Result<(), Box<Job>> {
        let mut q = lock(&self.queue);
        let bytes = job.bytes();
        if q.closed || q.jobs.len() >= QUEUE || q.bytes + bytes > QUEUE_BYTES {
            return Err(Box::new(job));
        }
        q.bytes += bytes;
        q.jobs.push_back(job);
        self.wake.notify_one();
        Ok(())
    }

    fn close(&self) {
        lock(&self.queue).closed = true;
        self.wake.notify_all();
    }

    /// The next job, waiting for one; `None` once closed.
    fn pop(&self) -> Option<Job> {
        let mut q = lock(&self.queue);
        loop {
            if q.closed {
                return None;
            }
            if let Some(job) = q.jobs.pop_front() {
                q.bytes -= job.bytes();
                return Some(job);
            }
            q = self.wake.wait(q).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// What reaches the UI from capture tasks and the detector thread. `epoch` says which
/// detector thread it came from; messages of a replaced one are ignored.
enum Msg {
    Loaded {
        epoch: u64,
        result: Result<(), String>,
    },
    Done {
        epoch: u64,
        key: ChannelKey,
        event: u64,
        result: Result<(CheckReport, Option<Picture>), String>,
        ms: u32,
        /// When the capture began (the frames' `t_ms` count from it).
        began: Instant,
        via: &'static str,
        test: bool,
    },
    /// The thread gave up (too many panics).
    Died { epoch: u64, why: String },
}

fn kind_of(l: detect::Label) -> Kind {
    match l {
        detect::Label::Person => Kind::Person,
        detect::Label::Vehicle => Kind::Vehicle,
        detect::Label::Animal => Kind::Animal,
    }
}

/// How long a check took, and when its capture began.
#[derive(Clone, Copy)]
struct Timing {
    ms: u32,
    began: Instant,
}

/// The time the report's picture was taken, in the seconds `now` counts: the capture began
/// `since_began_ms` ago, and the answer comes seconds later.
fn taken(report: &CheckReport, since_began_ms: i64, now: i64) -> i64 {
    let t_ms = report.frames.get(report.best_frame).map_or(0, |f| f.t_ms);
    now - (since_began_ms - t_ms) / 1000
}

/// A camera frame as the detector's input (NV12, tightly packed as the decoder makes it).
fn image_of(f: &Frame) -> Image<'_> {
    Image::Nv12 {
        width: f.width,
        height: f.height,
        y: &f.y,
        y_stride: f.width as usize,
        uv: &f.uv,
        uv_stride: f.chroma_width() as usize * 2,
    }
}

/// How a job ended, short of an error.
enum Outcome {
    Cancelled,
    Done(CheckReport, Option<Picture>),
}

/// Runs the shared check over the job's frames and takes a picture of the frame that best
/// represents it. A failed job (too few frames, late, detector error) is an `Err`.
fn run_job(engine: &dyn detect::Engine, job: &Job) -> Result<Outcome, String> {
    let frames: Vec<CheckFrame> = job
        .frames
        .iter()
        .map(|s| CheckFrame {
            image: image_of(&s.frame),
            t_ms: s.t_ms,
        })
        .collect();
    let interrupt = || {
        if job.cancel.load(Ordering::Relaxed) {
            Some(Interrupt::Cancelled)
        } else if Instant::now() > job.deadline {
            Some(Interrupt::Late)
        } else {
            None
        }
    };
    match detect::run(engine, &frames, &job.cfg, &interrupt) {
        Ok(report) => {
            let picture = job
                .frames
                .get(report.best_frame)
                .map(|s| picture_of(&s.frame, PICTURE_MAX_W));
            Ok(Outcome::Done(report, picture))
        }
        Err(CheckError::Interrupted(Interrupt::Cancelled)) => Ok(Outcome::Cancelled),
        Err(e) => Err(e.to_string()),
    }
}

/// The detector thread's body: load, then judge jobs until the queue closes.
fn worker_main(
    epoch: u64,
    shared: &Shared,
    load: impl FnOnce() -> Result<Box<dyn detect::Engine>, String>,
    threads: usize,
    tx: &Sender<Msg>,
    repaint: &Repaint,
) {
    let send = |m: Msg| {
        let _ = tx.send(m);
        repaint();
    };
    let engine = match catch_unwind(AssertUnwindSafe(load)) {
        Ok(Ok(e)) => e,
        Ok(Err(why)) => {
            return send(Msg::Loaded {
                epoch,
                result: Err(why),
            });
        }
        Err(_) => {
            let why = "the model loader crashed".to_owned();
            return send(Msg::Loaded {
                epoch,
                result: Err(why),
            });
        }
    };
    send(Msg::Loaded {
        epoch,
        result: Ok(()),
    });
    // One thread pool for the whole job loop, not one per frame.
    detect::with_threads(threads, || {
        let mut panics = 0;
        while let Some(job) = shared.pop() {
            if job.cancel.load(Ordering::Relaxed) {
                continue;
            }
            let started = Instant::now();
            let result = if started > job.deadline {
                Ok(Err("late".to_owned()))
            } else {
                catch_unwind(AssertUnwindSafe(|| run_job(engine.as_ref(), &job)))
            };
            let result = match result {
                Ok(Ok(Outcome::Cancelled)) => continue,
                Ok(Ok(Outcome::Done(report, picture))) => Ok((report, picture)),
                Ok(Err(why)) => Err(why),
                Err(_) => {
                    panics += 1;
                    Err("the detector crashed".to_owned())
                }
            };
            if result.is_ok() {
                panics = 0;
            }
            let ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
            send(Msg::Done {
                epoch,
                key: job.key,
                event: job.event,
                result,
                ms,
                began: job.began,
                via: job.via,
                test: job.test,
            });
            if panics >= MAX_PANICS {
                return send(Msg::Died {
                    epoch,
                    why: "the detector keeps crashing".into(),
                });
            }
        }
    });
}

/// Which live frames of a capture to keep: the first one seen, then the first at or after
/// each further [`STEP`]. Pure, with the time passed in, so it is tested on a fake clock.
#[derive(Default)]
struct Schedule {
    first: Option<Duration>,
    taken: usize,
}

impl Schedule {
    /// A new frame arrived at `now` (since the capture began): keep it?
    fn offer(&mut self, now: Duration) -> bool {
        let first = *self.first.get_or_insert(now);
        if self.taken < LIVE_FRAMES && now >= first + STEP * self.taken as u32 {
            self.taken += 1;
            return true;
        }
        false
    }

    /// No more frames are wanted at `now`: all taken, or the last one is overdue.
    fn finished(&self, now: Duration) -> bool {
        match self.first {
            Some(first) => {
                self.taken >= LIVE_FRAMES || now >= first + STEP * (LIVE_FRAMES as u32 - 1) + GRACE
            }
            None => false,
        }
    }
}

/// Why a capture produced no frames.
enum Fail {
    /// Cancelled: no verdict.
    Cancelled,
    Why(&'static str),
}

/// Joins the tile's pre-event frames to the live ones and applies the job's caps. Pre-event
/// frames are those decoded before `began` (and not too long before), minus the one that
/// is also the first live frame (the newest ring frame can be it).
fn assemble(began: Instant, ring: Vec<(Instant, Arc<Frame>)>, live: Vec<Shot>) -> Vec<Shot> {
    let first = live.first().map(|s| s.frame.clone());
    let mut shots: Vec<Shot> = ring
        .into_iter()
        .filter_map(|(at, frame)| {
            let age = began.checked_duration_since(at)?;
            let same = first.as_ref().is_some_and(|f| Arc::ptr_eq(f, &frame));
            (age <= PREROLL_MAX_AGE && !same).then(|| Shot {
                // Strictly negative: a frame under 1 ms old must not look live (t_ms 0).
                t_ms: -((age.as_millis() as i64).max(1)),
                frame,
            })
        })
        .collect();
    shots.extend(live);
    one_shape(&mut shots);
    cap_job(&mut shots);
    shots
}

/// Keeps the pictures shaped like the newest one. A camera's streams can show different parts
/// of the scene (4:3 and 16:9), so when a tile changes its stream during a check, everything
/// standing still would seem to have moved. When fewer than two are left, all stay.
fn one_shape(shots: &mut Vec<Shot>) {
    let shape = |s: &Shot| s.frame.width as f32 / s.frame.height.max(1) as f32;
    let Some(want) = shots.last().map(shape) else {
        return;
    };
    let fits = |s: &Shot| (shape(s) / want - 1.0).abs() < 0.02;
    if shots.iter().filter(|s| fits(s)).count() >= 2 {
        shots.retain(fits);
    }
}

/// Drops the oldest pre-event frames (never live ones, never below [`MIN_JOB_FRAMES`]
/// frames) until the job fits [`JOB_FRAMES`] and [`JOB_BYTES`].
fn cap_job(shots: &mut Vec<Shot>) {
    let mut bytes: usize = shots.iter().map(|s| pipeline::frame_bytes(&s.frame)).sum();
    while (shots.len() > JOB_FRAMES || bytes > JOB_BYTES)
        && shots.len() > MIN_JOB_FRAMES
        && shots.first().is_some_and(|s| s.t_ms < 0)
    {
        bytes -= pipeline::frame_bytes(&shots.remove(0).frame);
    }
}

/// Takes the burst's frames from `tile`: its pre-event frames, then live ones.
async fn capture(tile: &Arc<Tile>, cancel: &AtomicBool) -> Result<Vec<Shot>, Fail> {
    let tap = tile.tap();
    let began = Instant::now();
    let ring = tile.preroll();
    let (mut schedule, mut seen) = (Schedule::default(), 0);
    let mut frames = Vec::with_capacity(LIVE_FRAMES);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(Fail::Cancelled);
        }
        if tile.stopped() {
            return Err(Fail::Why("video stopped"));
        }
        let now = began.elapsed();
        if let Some((seq, frame)) = tap.latest()
            && seq != seen
        {
            seen = seq;
            if schedule.offer(now) {
                frames.push(Shot {
                    t_ms: now.as_millis() as i64,
                    frame,
                });
            }
        }
        if schedule.finished(now) {
            return Ok(assemble(began, ring, frames));
        }
        if schedule.first.is_none() && now >= FIRST_FRAME_TIMEOUT {
            return Err(Fail::Why("no video"));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Waits up to `limit` for `tile` to be stopped with its decoders finished; false if it isn't.
async fn gone(tile: &Tile, limit: Duration) -> bool {
    let began = Instant::now();
    while !(tile.stopped() && tile.decoder_done()) {
        if began.elapsed() >= limit {
            return false;
        }
        tokio::time::sleep(POLL).await;
    }
    true
}

/// Waits up to `limit` in all for every tile of `tiles` to be gone.
async fn gone_all(tiles: &[Arc<Tile>], limit: Duration) -> bool {
    let began = Instant::now();
    for t in tiles {
        if !gone(t, limit.saturating_sub(began.elapsed())).await {
            return false;
        }
    }
    true
}

/// How a fetch gets its slot.
enum SlotPlan {
    /// Not a headless fetch: none needed.
    None,
    Held(Slot),
    /// None free now but one is about to be: wait for it in the task.
    Wait(Arc<AtomicUsize>),
}

/// One headless fetch slot of a device, given back when dropped.
struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(counter: &Arc<AtomicUsize>) -> Option<Slot> {
        let was = counter.fetch_add(1, Ordering::AcqRel);
        if was >= FETCHES_PER_DEVICE {
            counter.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Slot(counter.clone()))
    }
}

impl Slot {
    /// Like [`Slot::take`], but polls for up to `limit` for one to free up.
    async fn wait(counter: &Arc<AtomicUsize>, limit: Duration) -> Option<Slot> {
        let began = Instant::now();
        loop {
            if let Some(slot) = Slot::take(counter) {
                return Some(slot);
            }
            if began.elapsed() >= limit {
                return None;
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Queues `job`, or answers "busy" at once (the UI never waits for the detector).
fn submit(shared: &Shared, tx: &Sender<Msg>, epoch: u64, job: Job) {
    if let Err(job) = shared.push(job) {
        log::debug!(
            "detector queue full: {} event {} dropped",
            job.key,
            job.event
        );
        let _ = tx.send(Msg::Done {
            epoch,
            key: job.key,
            event: job.event,
            result: Err("busy".into()),
            ms: 0,
            began: Instant::now(),
            via: job.via,
            test: job.test,
        });
    }
}

impl Drop for Labeler {
    fn drop(&mut self) {
        self.stop_worker();
    }
}

struct Worker {
    epoch: u64,
    shared: Arc<Shared>,
}

struct Inflight {
    event: u64,
    cancel: Arc<AtomicBool>,
    /// Fetching its own stream (not reading a tile).
    headless: bool,
}

/// Where a camera's "Test now" stands, until its result arrives as evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TestState {
    Running,
    /// No result: the reason, for the user ("no video", "busy", ...).
    Failed(String),
}

/// Owner of the detector thread, the merger and the bursts in flight. Lives in the app.
pub struct Labeler {
    rt: tokio::runtime::Handle,
    repaint: Repaint,
    merger: Merger,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    worker: Option<Worker>,
    /// The model the worker was started for (spec id and file), to notice a change.
    model: Option<(&'static str, PathBuf, usize)>,
    state: RunState,
    next_epoch: u64,
    next_headless: u64,
    /// At most one burst per camera.
    inflight: HashMap<ChannelKey, Inflight>,
    /// Headless fetches running per device (its key prefix).
    fetches: HashMap<String, Arc<AtomicUsize>>,
    /// Who streams a camera's headless handle: a new fetch waits for the old tile to be gone
    /// (the old one's stop would end the new stream), and reads the watch's tile if it runs.
    streams: Streams,
    /// Failed verdicts that need no epoch: no worker, nothing to capture, or a burst
    /// cancelled when the worker stopped. Handed to the merger by the next [`Labeler::poll`].
    failed: Vec<(ChannelKey, u64, &'static str)>,
    /// "Test now" checks in flight, one per camera; apart from `inflight` so a test never
    /// cancels an event's burst nor reaches the merger.
    tests: HashMap<ChannelKey, Inflight>,
    /// How each camera's last test stands (see [`Labeler::test_state`]).
    test_states: HashMap<ChannelKey, TestState>,
    next_test: u64,
    /// What judged checks saw, for the UI to take with [`Labeler::take_evidence`].
    evidence: Vec<Arc<Evidence>>,
    /// Write every check to the log (`nvrlink::checks`).
    log_checks: bool,
}

impl Labeler {
    pub fn new(rt: tokio::runtime::Handle, repaint: Repaint, streams: Streams) -> Self {
        let (tx, rx) = channel();
        Self {
            rt,
            repaint,
            merger: Merger::default(),
            tx,
            rx,
            worker: None,
            model: None,
            state: RunState::Off,
            next_epoch: 0,
            next_headless: 0,
            inflight: HashMap::new(),
            fetches: HashMap::new(),
            streams,
            failed: Vec::new(),
            tests: HashMap::new(),
            test_states: HashMap::new(),
            next_test: 0,
            evidence: Vec::new(),
            log_checks: true,
        }
    }

    pub fn state(&self) -> &RunState {
        &self.state
    }

    /// Whether each check is written to the log, one summary line and the boxes per frame.
    pub fn set_log_checks(&mut self, on: bool) {
        self.log_checks = on;
    }

    /// How the camera's last "Test now" stands; `None` once its result is in the evidence
    /// (or when none ran).
    pub fn test_state(&self, key: &str) -> Option<&TestState> {
        self.test_states.get(key)
    }

    /// Takes the evidence of the checks judged since the last call (oldest first).
    pub fn take_evidence(&mut self) -> Vec<Arc<Evidence>> {
        std::mem::take(&mut self.evidence)
    }

    /// The model is loaded and judging: cameras may use nvrlink's labels.
    pub fn ready(&self) -> bool {
        matches!(self.state, RunState::Ready { .. })
    }

    /// Makes the detector thread match `want` (the verified model file to run, or `None`
    /// for labels off). Cheap when nothing changed, so call it every frame. A model that
    /// failed to load stays failed until `want` changes (off and on again, or another model).
    pub fn sync_model(&mut self, want: Option<(&'static ModelSpec, PathBuf)>, threads: usize) {
        let key = want.as_ref().map(|(s, p)| (s.id, p.clone(), threads));
        if key == self.model {
            return;
        }
        self.stop_worker();
        self.model = key;
        let Some((spec, path)) = want else { return };
        self.next_epoch += 1;
        let epoch = self.next_epoch;
        let shared = Shared::new();
        let (tx, repaint, s) = (self.tx.clone(), self.repaint.clone(), shared.clone());
        let load = move || -> Result<Box<dyn detect::Engine>, String> {
            detect::verify(&path, spec).map_err(|e| e.to_string())?;
            let d = Detector::load(&path, spec).map_err(|e| e.to_string())?;
            Ok(Box::new(d))
        };
        let spawned = std::thread::Builder::new()
            .name("detector".into())
            .spawn(move || worker_main(epoch, &s, load, threads, &tx, &repaint));
        match spawned {
            Ok(_) => {
                self.worker = Some(Worker { epoch, shared });
                self.state = RunState::Loading;
            }
            Err(e) => self.state = RunState::Failed(format!("can't start the detector: {e}")),
        }
    }

    fn stop_worker(&mut self) {
        self.cancel_all();
        if let Some(w) = self.worker.take() {
            w.shared.close();
        }
        self.state = RunState::Off;
    }

    /// Cancels the bursts of every camera under `prefix` (a device signed out or removed)
    /// and forgets their event state.
    pub fn forget_device(&mut self, prefix: &str) {
        self.inflight.retain(|key, f| {
            let gone = key.starts_with(prefix);
            if gone {
                f.cancel.store(true, Ordering::Relaxed);
            }
            !gone
        });
        self.tests.retain(|key, f| {
            let gone = key.starts_with(prefix);
            if gone {
                f.cancel.store(true, Ordering::Relaxed);
            }
            !gone
        });
        self.test_states.retain(|key, _| !key.starts_with(prefix));
        self.merger.forget(prefix);
        self.streams.forget(prefix);
        self.failed.retain(|(key, ..)| !key.starts_with(prefix));
    }

    /// Cancels every burst in flight. Each gets a failed verdict, so a camera's held kinds
    /// pass as its own instead of waiting for the event's deadline.
    pub fn cancel_all(&mut self) {
        for (key, f) in self.inflight.drain() {
            f.cancel.store(true, Ordering::Relaxed);
            self.failed.push((key, f.event, "cancelled"));
        }
        // A cancelled test has no verdict to give: it just stops.
        for f in self.tests.values() {
            f.cancel.store(true, Ordering::Relaxed);
        }
        self.tests.clear();
        self.test_states.clear();
    }

    /// Whether the merger follows an open event (its clock must keep ticking).
    pub fn has_events(&self) -> bool {
        self.merger.has_events()
    }

    /// An alert edge from the recorder (see [`Merger::on_edge`]).
    pub fn on_edge(&mut self, key: &str, mode: Mode, e: &Edge, now: i64) -> Vec<Action> {
        self.merger.on_edge(key, mode, e, now)
    }

    /// "Always watch" saw movement start or end (see [`Merger::on_watch`]).
    pub fn on_watch(
        &mut self,
        key: &str,
        channel: u8,
        mode: Mode,
        active: bool,
        now: i64,
    ) -> Vec<Action> {
        self.merger.on_watch(key, channel, mode, active, now)
    }

    /// Advance the merger's clock (see [`Merger::tick`]).
    pub fn tick(&mut self, now: i64) -> Vec<Action> {
        self.merger.tick(now)
    }

    /// Takes in what the detector thread and the captures reported since the last call and
    /// returns what the merger makes of it. Cheap; call every frame.
    pub fn poll(&mut self) -> Vec<Action> {
        let mut out = Vec::new();
        while let Ok(msg) = self.rx.try_recv() {
            let epoch = match &msg {
                Msg::Loaded { epoch, .. } | Msg::Done { epoch, .. } | Msg::Died { epoch, .. } => {
                    *epoch
                }
            };
            if self.worker.as_ref().is_none_or(|w| w.epoch != epoch) {
                continue;
            }
            match msg {
                Msg::Loaded { result: Ok(()), .. } => {
                    log::info!("detector ready");
                    self.state = RunState::Ready { ms_per_frame: None };
                }
                Msg::Loaded {
                    result: Err(why), ..
                } => {
                    log::warn!("detector not loaded: {why}");
                    self.fail_worker(why);
                }
                Msg::Died { why, .. } => {
                    log::error!("detector stopped: {why}");
                    self.fail_worker(why);
                }
                Msg::Done {
                    key,
                    event,
                    result,
                    ms,
                    began,
                    via,
                    test: true,
                    ..
                } => {
                    if self.tests.get(&key).is_none_or(|f| f.event != event) {
                        continue; // cancelled or replaced meanwhile
                    }
                    self.tests.remove(&key);
                    self.finish_test(key, result, Timing { ms, began }, via);
                }
                Msg::Done {
                    key,
                    event,
                    result,
                    ms,
                    began,
                    via,
                    ..
                } => {
                    if self.inflight.get(&key).is_none_or(|f| f.event != event) {
                        continue; // cancelled or replaced meanwhile
                    }
                    self.inflight.remove(&key);
                    let verdict = self.judged(&key, event, &result, ms, via);
                    self.log_check(&key, Some(event), &result, ms, via);
                    if let Ok((report, picture)) = result {
                        let timing = Timing { ms, began };
                        self.push_evidence(&key, Some(event), report, picture, timing, via);
                    }
                    out.extend(self.merger.on_verdict(&key, event, verdict));
                }
            }
        }
        for (key, event, via) in std::mem::take(&mut self.failed) {
            log::debug!("verdict {key} event {event}: failed, no answer ({via})");
            out.extend(self.merger.on_verdict(&key, event, Verdict::Failed));
        }
        out
    }

    fn push_evidence(
        &mut self,
        key: &str,
        event: Option<u64>,
        report: CheckReport,
        picture: Option<Picture>,
        timing: Timing,
        via: &'static str,
    ) {
        self.evidence.push(Arc::new(Evidence {
            key: key.to_owned(),
            event,
            test: event.is_none(),
            at: Instant::now(),
            wall: taken(
                &report,
                timing.began.elapsed().as_millis() as i64,
                crate::clock::now_display(),
            ),
            via,
            total_ms: timing.ms,
            report,
            picture: picture.map(Arc::new),
        }));
    }

    /// A "Test now" check came back: its result is evidence only, or a failure to show.
    fn finish_test(
        &mut self,
        key: ChannelKey,
        result: Result<(CheckReport, Option<Picture>), String>,
        timing: Timing,
        via: &'static str,
    ) {
        self.log_check(&key, None, &result, timing.ms, via);
        match result {
            Ok((report, picture)) => {
                self.test_states.remove(&key);
                self.push_evidence(&key, None, report, picture, timing, via);
            }
            Err(why) => {
                self.test_states.insert(key, TestState::Failed(why));
            }
        }
    }

    fn fail_worker(&mut self, why: String) {
        self.cancel_all();
        if let Some(w) = self.worker.take() {
            w.shared.close();
        }
        self.state = RunState::Failed(why);
    }

    /// Writes the check to the log (target `nvrlink::checks`, at info) when that is on.
    fn log_check(
        &self,
        key: &str,
        event: Option<u64>,
        result: &Result<(CheckReport, Option<Picture>), String>,
        ms: u32,
        via: &str,
    ) {
        if !self.log_checks {
            return;
        }
        const TARGET: &str = "nvrlink::checks";
        match result {
            Ok((report, _)) => {
                let header = detect::report::LogHeader {
                    camera: key,
                    event,
                    test: event.is_none(),
                    via,
                    total_ms: ms,
                };
                for line in detect::report::log_lines(&header, report) {
                    log::info!(target: TARGET, "{line}");
                }
            }
            Err(why) => {
                let what = event.map_or("test".to_owned(), |e| format!("event={e}"));
                log::info!(target: TARGET, "check cam={key} {what} failed: {why} ({via})");
            }
        }
    }

    /// Logs a result, folds its time into the average and turns it into the merger's verdict.
    fn judged(
        &mut self,
        key: &str,
        event: u64,
        result: &Result<(CheckReport, Option<Picture>), String>,
        ms: u32,
        via: &str,
    ) -> Verdict {
        match result {
            Ok((report, _picture)) => {
                let kinds: Vec<(Kind, f32)> = report
                    .found
                    .iter()
                    .map(|&(l, score)| (kind_of(l), score))
                    .collect();
                if let RunState::Ready { ms_per_frame } = &mut self.state {
                    // Per job, not per frame: a coarse average is all Settings shows.
                    *ms_per_frame = Some(ms_per_frame.map_or(ms, |old| (old * 3 + ms) / 4));
                }
                let list = if kinds.is_empty() {
                    "nothing".to_owned()
                } else {
                    kinds
                        .iter()
                        .map(|(k, s)| format!("{} {s:.2}", k.label()))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let pre = report.frames.iter().filter(|f| f.t_ms < 0).count();
                log::debug!(
                    "verdict {key} event {event}: {list} in {ms} ms, frames={} (pre {pre}) ({via})",
                    report.frames.len()
                );
                Verdict::Found(kinds.iter().map(|&(k, _)| k).collect())
            }
            Err(why) => {
                log::debug!("verdict {key} event {event}: failed, {why} ({via})");
                Verdict::Failed
            }
        }
    }

    /// Starts capturing and judging `burst`. The answer comes through [`Labeler::poll`].
    pub fn start(&mut self, burst: Burst) {
        self.launch(burst, false);
    }

    /// Runs one check of `key` right away with `cfg` (the tuning being edited), apart from
    /// any event: a burst in flight keeps going, and the result never reaches the merger or
    /// the alert list. Follow it with [`Labeler::test_state`] and the evidence.
    pub fn test(&mut self, key: ChannelKey, source: Option<FrameSource>, cfg: CheckConfig) {
        self.next_test += 1;
        let event = self.next_test;
        // A headless fetch for the same camera would share its preview handle with the
        // event burst's: one's stop would end the other's stream.
        let headless = matches!(source, Some(FrameSource::Headless(_)));
        if headless && self.inflight.contains_key(&key) {
            self.test_states
                .insert(key, TestState::Failed("busy with an event".into()));
            return;
        }
        let burst = Burst {
            key,
            event,
            source,
            cfg,
        };
        self.launch(burst, true);
    }

    /// An event's check needs the camera's stream, so a "Test now" that fetches its own is
    /// cancelled (told to the Tune tab), not left to make the event wait and fail as busy.
    /// Returns whether one was cancelled (its slot is about to be freed).
    fn cancel_headless_test(&mut self, key: &str) -> bool {
        if self.tests.get(key).is_some_and(|t| t.headless)
            && let Some(old) = self.tests.remove(key)
        {
            old.cancel.store(true, Ordering::Relaxed);
            self.test_states.insert(
                key.to_owned(),
                TestState::Failed("cancelled by an event".into()),
            );
            return true;
        }
        false
    }

    fn launch(&mut self, burst: Burst, test: bool) {
        let Burst {
            key,
            event,
            source,
            cfg,
        } = burst;
        let table = if test {
            &mut self.tests
        } else {
            &mut self.inflight
        };
        if let Some(old) = table.remove(&key) {
            old.cancel.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let Some(w) = &self.worker else {
            return self.answer(key, event, test, "the model isn't ready");
        };
        let (epoch, shared) = (w.epoch, w.shared.clone());
        // A slot held now, or the device's counter to wait on in the task (a cancelled test
        // is freeing one).
        let (tile, slot, guard, via, launch) = match source {
            None => return self.answer(key, event, test, "no video"),
            Some(FrameSource::Tile(t)) => (t, SlotPlan::None, None, "tile tap", None),
            Some(FrameSource::Headless(opts)) => {
                self.next_headless += 1;
                let fresh = Tile::new(HEADLESS_TILE_ID + self.next_headless, key.clone());
                match self.streams.claim_fetch(&key, &fresh) {
                    // The watch streams this camera already: read its tile.
                    Claim::Reuse(t) => (t, SlotPlan::None, None, "watch tile", None),
                    Claim::Own { guard, wait } => {
                        // The test's own slot may be the last one: it is freed once the
                        // test's task notices, so wait for it in the task.
                        let freeing = !test && self.cancel_headless_test(&key);
                        let prefix = key.rsplit_once('/').map_or(key.as_str(), |(p, _)| p);
                        let counter = self.fetches.entry(prefix.to_owned()).or_default();
                        let slot = match Slot::take(counter) {
                            Some(s) => SlotPlan::Held(s),
                            None if freeing => SlotPlan::Wait(counter.clone()),
                            // Returning drops the guard, which stops `fresh`.
                            None => return self.answer(key, event, test, "busy"),
                        };
                        (
                            fresh,
                            slot,
                            Some(guard),
                            "headless sub-stream",
                            Some((opts, wait)),
                        )
                    }
                }
            }
        };
        let headless = guard.is_some();
        let table = if test {
            self.test_states.insert(key.clone(), TestState::Running);
            &mut self.tests
        } else {
            &mut self.inflight
        };
        table.insert(
            key.clone(),
            Inflight {
                event,
                cancel: cancel.clone(),
                headless,
            },
        );
        let tx = self.tx.clone();
        let repaint = self.repaint.clone();
        let rt = self.rt.clone();
        self.rt.spawn(async move {
            let _guard = guard;
            let _slot = match slot {
                SlotPlan::Held(s) => Some(s),
                SlotPlan::None => None,
                SlotPlan::Wait(counter) => match Slot::wait(&counter, PREVIOUS_GONE).await {
                    Some(s) => Some(s),
                    None => {
                        let _ = tx.send(Msg::Done {
                            epoch,
                            key,
                            event,
                            result: Err("busy".into()),
                            ms: 0,
                            began: Instant::now(),
                            via,
                            test,
                        });
                        return repaint();
                    }
                },
            };
            if let Some((opts, wait)) = launch {
                if !gone_all(&wait, PREVIOUS_GONE).await {
                    let _ = tx.send(Msg::Done {
                        epoch,
                        key,
                        event,
                        result: Err("busy".into()),
                        ms: 0,
                        began: Instant::now(),
                        via,
                        test,
                    });
                    return repaint();
                }
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                // Never drawn: no repaint per frame.
                let quiet: Repaint = Arc::new(|| {});
                pipeline::spawn(tile.clone(), Source::Live(opts), HwMode::Off, quiet, &rt);
            }
            let began = Instant::now();
            let frames = match capture(&tile, &cancel).await {
                Ok(f) => f,
                Err(Fail::Cancelled) => return,
                Err(Fail::Why(why)) => {
                    let _ = tx.send(Msg::Done {
                        epoch,
                        key,
                        event,
                        result: Err(why.into()),
                        ms: 0,
                        began: Instant::now(),
                        via,
                        test,
                    });
                    return repaint();
                }
            };
            let job = Job {
                key,
                event,
                frames,
                cfg,
                cancel,
                began,
                deadline: Instant::now() + JOB_DEADLINE,
                via,
                test,
            };
            submit(&shared, &tx, epoch, job);
            repaint();
        });
    }

    /// A failed verdict without capturing anything, delivered by the next [`poll`]. It
    /// skips the epoch filter and the in-flight table: it must arrive whether or not a
    /// worker runs, and leaves nothing behind.
    ///
    /// [`poll`]: Labeler::poll
    fn answer(&mut self, key: ChannelKey, event: u64, test: bool, why: &'static str) {
        if test {
            self.test_states.insert(key, TestState::Failed(why.into()));
        } else {
            self.failed.push((key, event, why));
        }
        (self.repaint)();
    }
}

/// The check settings for camera `key`: its sensitivity preset, with the classes the
/// camera's alert kinds switch off.
pub fn config_for(labels: &Labels, alerts: &Alerts, key: &str) -> CheckConfig {
    let preset = match labels.sensitivity_for(key) {
        Sensitivity::Low => Preset::Low,
        Sensitivity::Normal => Preset::Normal,
        Sensitivity::High => Preset::High,
    };
    let mut cfg = CheckConfig::preset(preset);
    if let Some(t) = labels.tuning_for(key) {
        for (rule, c) in cfg.rules.iter_mut().zip([t.person, t.vehicle, t.animal]) {
            rule.score = c.score;
            // Percent of the picture height here, a fraction in the check.
            rule.min_size = c.min_size_pct / 100.0;
        }
        if let detect::Movement::Track(p) = &mut cfg.movement {
            p.min_shift = t.movement;
        }
    }
    cfg.crops.enabled = labels.hd_crops;
    let kinds = alerts.kinds_for(key);
    for label in [
        detect::Label::Person,
        detect::Label::Vehicle,
        detect::Label::Animal,
    ] {
        cfg.rules[label as usize].enabled = kinds[kind_of(label).index()];
    }
    cfg
}

/// The preview handle of a headless fetch of `channel`.
pub fn headless_handle(channel: u8) -> u32 {
    HEADLESS_HANDLE_BASE + u32::from(channel)
}

/// Options for a headless fetch: the camera's own, on `stream` with a handle of its own (so it can't replace a tile's stream on the same connection).
pub fn headless_opts(live: &LiveOpts, stream: StreamKind) -> LiveOpts {
    LiveOpts {
        stream,
        handle: Some(headless_handle(live.channel)),
        ..live.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::RecvTimeoutError;

    fn frame(luma: u8) -> Arc<Frame> {
        Arc::new(Frame {
            width: 4,
            height: 4,
            y: vec![luma; 16],
            uv: vec![128; 8],
            color: video::ColorSpace::Bt709,
            full_range: false,
            pts_us: None,
            hw: false,
        })
    }

    fn shot(t_ms: i64, luma: u8) -> Shot {
        Shot {
            t_ms,
            frame: frame(luma),
        }
    }

    /// A frame of `bytes` bytes (all luma).
    fn big(bytes: usize) -> Arc<Frame> {
        Arc::new(Frame {
            width: bytes as u32,
            height: 1,
            y: vec![0; bytes],
            uv: Vec::new(),
            color: video::ColorSpace::Bt709,
            full_range: false,
            pts_us: None,
            hw: false,
        })
    }

    fn job(key: &str, event: u64, cancel: bool) -> Job {
        Job {
            key: key.to_owned(),
            event,
            frames: vec![shot(0, 10), shot(500, 200)],
            // The worker-mechanics tests use the 0.6.0 luma check: the fake engine's
            // box never moves, which the tracker (rightly) treats as still.
            cfg: CheckConfig::v060(Preset::Normal),
            cancel: Arc::new(AtomicBool::new(cancel)),
            began: Instant::now(),
            deadline: Instant::now() + JOB_DEADLINE,
            via: "test",
            test: false,
        }
    }

    /// Finds one big "person" in every frame.
    struct Fake {
        panic: bool,
    }

    impl detect::Engine for Fake {
        fn input(&self) -> u32 {
            640
        }

        fn detect(&self, _: &Image) -> Result<Vec<detect::Detection>, detect::DetectError> {
            assert!(!self.panic, "test panic");
            Ok(vec![detect::Detection {
                label: detect::Label::Person,
                class: 0,
                score: 0.9,
                bbox: [0.0, 0.0, 4.0, 4.0],
                scale: 10.0,
            }])
        }
    }

    fn spawn_worker(engine: Fake) -> (Arc<Shared>, Receiver<Msg>) {
        let shared = Shared::new();
        let (tx, rx) = channel();
        let s = shared.clone();
        let repaint: Repaint = Arc::new(|| {});
        std::thread::spawn(move || {
            worker_main(
                1,
                &s,
                || Ok(Box::new(engine) as Box<dyn detect::Engine>),
                1,
                &tx,
                &repaint,
            );
        });
        (shared, rx)
    }

    fn next(rx: &Receiver<Msg>) -> Msg {
        rx.recv_timeout(Duration::from_secs(5)).expect("a message")
    }

    #[test]
    fn full_queue_answers_busy_at_once() {
        let shared = Shared::new(); // nobody consumes it
        let (tx, rx) = channel();
        for i in 0..QUEUE as u64 {
            submit(&shared, &tx, 1, job("a/ch0", i, false));
        }
        assert!(rx.try_recv().is_err(), "room for {QUEUE} jobs");
        submit(&shared, &tx, 1, job("a/ch0", 99, false));
        match rx.try_recv() {
            Ok(Msg::Done {
                event: 99,
                result: Err(why),
                ..
            }) => assert_eq!(why, "busy"),
            _ => panic!("expected an immediate busy verdict"),
        }
    }

    #[test]
    fn cancelled_job_gets_no_verdict() {
        let (shared, rx) = spawn_worker(Fake { panic: false });
        assert!(matches!(next(&rx), Msg::Loaded { result: Ok(()), .. }));
        shared.push(job("a/ch0", 1, true)).ok().unwrap();
        shared.push(job("a/ch1", 2, false)).ok().unwrap();
        // Only the second job reports; the cancelled first one is skipped silently.
        match next(&rx) {
            Msg::Done { event, result, .. } => {
                assert_eq!(event, 2);
                assert_eq!(result.unwrap().0.found[0].0, detect::Label::Person);
            }
            _ => panic!("expected a verdict"),
        }
        shared.close();
        assert!(matches!(
            rx.recv_timeout(Duration::from_millis(200)),
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn one_frame_is_not_enough_to_judge_motion() {
        let mut j = job("a/ch0", 1, false);
        j.frames.truncate(1);
        assert_eq!(
            run_job(&Fake { panic: false }, &j).err().as_deref(),
            Some("too few frames")
        );
    }

    #[test]
    fn late_job_is_dropped() {
        let (shared, rx) = spawn_worker(Fake { panic: false });
        assert!(matches!(next(&rx), Msg::Loaded { .. }));
        let mut j = job("a/ch0", 1, false);
        j.deadline = Instant::now() - Duration::from_secs(1);
        shared.push(j).ok().unwrap();
        match next(&rx) {
            Msg::Done { result, .. } => assert_eq!(result.unwrap_err(), "late"),
            _ => panic!("expected a verdict"),
        }
        shared.close();
    }

    #[test]
    fn three_panics_in_a_row_stop_the_worker() {
        let (shared, rx) = spawn_worker(Fake { panic: true });
        assert!(matches!(next(&rx), Msg::Loaded { .. }));
        for i in 0..MAX_PANICS as u64 {
            shared.push(job("a/ch0", i, false)).ok().unwrap();
        }
        for _ in 0..MAX_PANICS {
            match next(&rx) {
                Msg::Done { result, .. } => assert_eq!(result.unwrap_err(), "the detector crashed"),
                _ => panic!("expected a failed verdict"),
            }
        }
        assert!(matches!(next(&rx), Msg::Died { .. }));
    }

    #[test]
    fn capture_schedule_takes_first_then_one_per_half_second() {
        let ms = Duration::from_millis;
        let mut s = Schedule::default();
        assert!(!s.finished(ms(0)), "nothing seen yet");
        assert!(s.offer(ms(300))); // t0
        for t in (340..800).step_by(40) {
            // Frames before t0 + 0.5 s are skipped.
            assert!(!s.offer(ms(t)), "{t}");
        }
        for k in 1..LIVE_FRAMES as u64 {
            assert!(!s.finished(ms(300 + 500 * k - 40)));
            assert!(s.offer(ms(300 + 500 * k + 20)), "frame {k}");
            assert!(!s.offer(ms(300 + 500 * k + 60)));
        }
        assert!(s.finished(ms(2400)), "five frames taken");
        assert!(!s.offer(ms(3400)));
    }

    #[test]
    fn capture_stops_waiting_for_an_overdue_frame() {
        let ms = Duration::from_millis;
        let mut s = Schedule::default();
        assert!(s.offer(ms(0)));
        assert!(s.offer(ms(500)));
        assert!(!s.finished(ms(2999)));
        assert!(s.finished(ms(3000)), "the +2 s frame is a second late");
    }

    fn pre(began: Instant, ago_ms: u64, f: &Arc<Frame>) -> (Instant, Arc<Frame>) {
        (began - Duration::from_millis(ago_ms), f.clone())
    }

    #[test]
    fn pre_event_frames_come_first_with_negative_times() {
        let began = Instant::now();
        let ring: Vec<_> = [1500, 1000, 500]
            .iter()
            .map(|&ago| pre(began, ago, &frame(1)))
            .collect();
        let live = vec![shot(0, 9), shot(500, 9)];
        let shots = assemble(began, ring, live);
        let times: Vec<_> = shots.iter().map(|s| s.t_ms).collect();
        assert_eq!(times, [-1500, -1000, -500, 0, 500]);
    }

    #[test]
    fn a_pre_event_frame_under_a_millisecond_old_is_still_before_the_event() {
        let began = Instant::now();
        let ring = vec![pre(began, 0, &frame(1))];
        let shots = assemble(began, ring, vec![shot(0, 9)]);
        let times: Vec<_> = shots.iter().map(|s| s.t_ms).collect();
        assert_eq!(times, [-1, 0], "never 0, which means live");
    }

    #[test]
    fn the_ring_frame_that_is_the_first_live_frame_is_not_repeated() {
        let began = Instant::now();
        let f = frame(5);
        let ring = vec![pre(began, 1000, &frame(1)), pre(began, 30, &f)];
        let live = vec![Shot { t_ms: 0, frame: f }];
        assert_eq!(assemble(began, ring, live).len(), 2);
    }

    #[test]
    fn stale_pre_event_frames_are_left_out() {
        let began = Instant::now();
        let ring = vec![pre(began, 60_000, &frame(1))];
        assert_eq!(assemble(began, ring, vec![shot(0, 9)]).len(), 1);
    }

    #[test]
    fn job_cap_drops_pre_event_frames_first_and_keeps_three() {
        // Frame count: 5 live + 6 pre-event frames is over 8; the three oldest go.
        let mut shots: Vec<Shot> = (-6..0).map(|i| shot(i * 500, 1)).collect();
        shots.extend((0..5).map(|i| shot(i * 500, 1)));
        cap_job(&mut shots);
        assert_eq!(shots.len(), JOB_FRAMES);
        assert_eq!(shots[0].t_ms, -1500, "the oldest were dropped");
        assert_eq!(shots.iter().filter(|s| s.t_ms >= 0).count(), 5, "live stay");
        // Bytes: five 20 MB frames are over 64 MB; pre-event frames all go, live stay.
        let mut shots: Vec<Shot> = [-1000, -500, 0, 500, 1000, 1500, 2000]
            .iter()
            .map(|&t| Shot {
                t_ms: t,
                frame: big(20_000_000),
            })
            .collect();
        cap_job(&mut shots);
        assert_eq!(shots.len(), 5);
        assert!(shots.iter().all(|s| s.t_ms >= 0));
        // Never below three frames, even over the byte cap.
        let mut shots: Vec<Shot> = [-1000, -500, 0]
            .iter()
            .map(|&t| Shot {
                t_ms: t,
                frame: big(30_000_000),
            })
            .collect();
        cap_job(&mut shots);
        assert_eq!(shots.len(), 3);
    }

    #[test]
    fn a_queue_over_its_byte_cap_answers_busy() {
        let shared = Shared::new();
        let (tx, rx) = channel();
        let heavy = |event| {
            let mut j = job("a/ch0", event, false);
            j.frames = vec![Shot {
                t_ms: 0,
                frame: big(60_000_000),
            }];
            j
        };
        submit(&shared, &tx, 1, heavy(1));
        submit(&shared, &tx, 1, heavy(2));
        assert!(rx.try_recv().is_err(), "120 MB fits in 160 MB");
        submit(&shared, &tx, 1, heavy(3));
        assert!(matches!(
            rx.try_recv(),
            Ok(Msg::Done {
                event: 3,
                result: Err(_),
                ..
            })
        ));
        // Taking a job off frees its bytes.
        assert!(shared.pop().is_some());
        submit(&shared, &tx, 1, heavy(4));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn custom_limits_at_the_preset_values_judge_like_the_preset() {
        let alerts = Alerts::default();
        for (sens, preset) in [
            (Sensitivity::Low, Preset::Low),
            (Sensitivity::Normal, Preset::Normal),
            (Sensitivity::High, Preset::High),
        ] {
            let mut labels = Labels {
                sensitivity: sens,
                ..Labels::default()
            };
            let plain = config_for(&labels, &alerts, "a/ch0");
            labels.set_custom("a/ch0", Some(crate::settings::Tuning::from_preset(sens)));
            let custom = config_for(&labels, &alerts, "a/ch0");
            for i in 0..3 {
                assert!(
                    (plain.rules[i].score - custom.rules[i].score).abs() < 1e-6,
                    "{preset:?}"
                );
                assert!((plain.rules[i].min_size - custom.rules[i].min_size).abs() < 1e-6);
            }
            assert_eq!(plain.movement, custom.movement);
        }
    }

    #[test]
    fn custom_limits_and_hd_crops_reach_the_check() {
        let mut labels = Labels::default();
        assert!(
            config_for(&labels, &Alerts::default(), "a/ch0")
                .crops
                .enabled,
            "crops are on by default and the preset has room for them"
        );
        let mut t = crate::settings::Tuning::from_preset(Sensitivity::Normal);
        t.movement = 0.8;
        t.vehicle.score = 0.9;
        t.vehicle.min_size_pct = 20.0;
        labels.set_custom("a/ch0", Some(t));
        labels.hd_crops = false;
        let cfg = config_for(&labels, &Alerts::default(), "a/ch0");
        let v = cfg.rules[detect::Label::Vehicle as usize];
        assert!((v.score - 0.9).abs() < 1e-6 && (v.min_size - 0.2).abs() < 1e-6);
        assert!(!cfg.crops.enabled);
        let detect::Movement::Track(p) = cfg.movement else {
            panic!("the preset tracks movement");
        };
        assert_eq!(p.min_shift, 0.8);
        // Another camera keeps the preset.
        let other = config_for(&labels, &Alerts::default(), "a/ch1");
        assert!(other.rules[detect::Label::Vehicle as usize].score < 0.9);
    }

    fn rig_with_worker() -> (tokio::runtime::Runtime, Labeler, Arc<AtomicBool>) {
        let (rt, mut l) = labeler();
        l.worker = Some(Worker {
            epoch: 1,
            shared: Shared::new(),
        });
        let cancel = Arc::new(AtomicBool::new(false));
        l.inflight.insert(
            "a/ch0".into(),
            Inflight {
                event: 7,
                cancel: cancel.clone(),
                headless: false,
            },
        );
        (rt, l, cancel)
    }

    #[test]
    fn a_test_check_leaves_an_event_burst_and_the_merger_alone() {
        let (_rt, mut l, burst_cancel) = rig_with_worker();
        // A test with no video fails on its own, without touching the burst.
        l.test("a/ch0".into(), None, CheckConfig::preset(Preset::Normal));
        assert_eq!(
            l.test_state("a/ch0"),
            Some(&TestState::Failed("no video".into()))
        );
        assert!(!burst_cancel.load(Ordering::Relaxed));
        assert_eq!(l.inflight["a/ch0"].event, 7);
        assert!(l.poll().is_empty(), "no merger action from a failed test");
        // A test result arrives: evidence only, flagged as a test.
        l.tests.insert(
            "a/ch0".into(),
            Inflight {
                event: 3,
                cancel: Arc::new(AtomicBool::new(false)),
                headless: false,
            },
        );
        l.tx.send(Msg::Done {
            epoch: 1,
            key: "a/ch0".into(),
            event: 3,
            result: Ok((CheckReport::default(), None)),
            ms: 5,
            began: Instant::now(),
            via: "test",
            test: true,
        })
        .unwrap();
        assert!(l.poll().is_empty(), "no merger action from a test result");
        let ev = l.take_evidence();
        assert_eq!(ev.len(), 1);
        assert!(ev[0].test && ev[0].event.is_none());
        assert!(l.test_state("a/ch0").is_none());
        assert!(
            !burst_cancel.load(Ordering::Relaxed),
            "the burst still runs"
        );
        assert_eq!(l.inflight["a/ch0"].event, 7);
    }

    #[test]
    fn cancelling_everything_also_stops_tests() {
        let (_rt, mut l, _) = rig_with_worker();
        let cancel = Arc::new(AtomicBool::new(false));
        l.tests.insert(
            "a/ch0".into(),
            Inflight {
                event: 1,
                cancel: cancel.clone(),
                headless: false,
            },
        );
        l.test_states.insert("a/ch0".into(), TestState::Running);
        l.cancel_all();
        assert!(cancel.load(Ordering::Relaxed));
        assert!(l.test_state("a/ch0").is_none());
    }

    #[test]
    fn headless_handles_clear_every_other_handle() {
        // The usual handles of `start_video_with_handle`: Main 0, Sub 256, Extern 1024, each
        // plus the channel.
        let bc = include_str!("../../bc/src/bc_protocol/stream.rs");
        for base in [
            "StreamKind::Main => 0,",
            "StreamKind::Sub => 256,",
            "StreamKind::Extern => 1024,",
        ] {
            assert!(bc.contains(base), "the usual handles changed: {base}");
        }
        let usual: Vec<u32> = [0u32, 256, 1024]
            .iter()
            .flat_map(|b| (0..=255).map(move |ch| b + ch))
            .collect();
        for ch in 0..=255u8 {
            let h = headless_handle(ch);
            assert_eq!(h, 1536 + u32::from(ch));
            assert!(!usual.contains(&h), "handle {h} is in use");
        }
    }

    fn labeler() -> (tokio::runtime::Runtime, Labeler) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let repaint: Repaint = Arc::new(|| {});
        let l = Labeler::new(rt.handle().clone(), repaint, Streams::default());
        (rt, l)
    }

    fn motion_edge(kind: Kind, at: i64) -> Edge {
        Edge {
            channel: 0,
            kind,
            active: true,
            at,
            origin: crate::alerts::Origin::Camera,
        }
    }

    /// Opens a Both-mode event holding a Person, as the camera reports it; returns the
    /// burst's event id.
    fn held_person(l: &mut Labeler) -> u64 {
        let mut actions = l.on_edge("a/ch0", Mode::Both, &motion_edge(Kind::Motion, 100), 100);
        actions.extend(l.on_edge("a/ch0", Mode::Both, &motion_edge(Kind::Person, 101), 101));
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Emit(_, e) if e.kind == Kind::Person)),
            "held until the verdict"
        );
        actions
            .iter()
            .find_map(|a| match a {
                Action::Burst { event, .. } => Some(*event),
                Action::Emit(..) => None,
            })
            .expect("a burst")
    }

    fn passes_person_as_camera(actions: &[Action]) -> bool {
        actions.iter().any(|a| {
            matches!(a, Action::Emit(_, e)
                if e.kind == Kind::Person && e.origin == crate::alerts::Origin::Camera)
        })
    }

    #[test]
    fn checked_mode_fails_open_when_no_worker_runs() {
        let (_rt, mut l) = labeler();
        let event = held_person(&mut l);
        l.start(Burst {
            key: "a/ch0".into(),
            event,
            source: None,
            cfg: CheckConfig::preset(Preset::Normal),
        });
        assert!(passes_person_as_camera(&l.poll()));
        assert!(l.inflight.is_empty(), "no ghost entry");
    }

    #[test]
    fn checked_mode_fails_open_when_the_worker_dies_with_a_burst_in_flight() {
        let (_rt, mut l) = labeler();
        let event = held_person(&mut l);
        l.worker = Some(Worker {
            epoch: 1,
            shared: Shared::new(),
        });
        l.inflight.insert(
            "a/ch0".into(),
            Inflight {
                event,
                cancel: Arc::new(AtomicBool::new(false)),
                headless: false,
            },
        );
        l.fail_worker("gone".into());
        assert!(passes_person_as_camera(&l.poll()));
    }

    #[test]
    fn a_new_headless_fetch_waits_for_the_old_tile_to_go() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let old = Tile::new(1, "old".into());
            assert!(
                !gone(&old, Duration::from_millis(100)).await,
                "still running"
            );
            let waiting = tokio::spawn({
                let old = old.clone();
                async move { gone(&old, Duration::from_secs(5)).await }
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(!waiting.is_finished());
            old.stop();
            assert!(waiting.await.unwrap());
        });
    }

    fn headless_source() -> Option<FrameSource> {
        let live = LiveOpts {
            // TEST-NET-1: nothing answers here, and the spawned tasks never run anyway.
            host: "192.0.2.1".parse().unwrap(),
            port: 9,
            user: "admin".into(),
            password: Arc::new("not-a-real-password".into()),
            channel: 0,
            stream: StreamKind::Sub,
            handle: None,
            guard: pipeline::LoginGuard::new(false),
        };
        Some(FrameSource::Headless(headless_opts(&live, StreamKind::Sub)))
    }

    fn worker_labeler() -> (tokio::runtime::Runtime, Labeler) {
        let (rt, mut l) = labeler();
        l.worker = Some(Worker {
            epoch: 1,
            shared: Shared::new(),
        });
        (rt, l)
    }

    fn event_burst(source: Option<FrameSource>) -> Burst {
        Burst {
            key: "a/ch0".into(),
            event: 1,
            source,
            cfg: CheckConfig::preset(Preset::Normal),
        }
    }

    #[test]
    fn a_check_reads_the_watchs_tile_instead_of_a_second_stream() {
        let (_rt, mut l) = worker_labeler();
        let watch = l
            .streams
            .start_watch("a/ch0", || Tile::new(1, "a/ch0".into()))
            .unwrap();
        l.start(event_burst(headless_source()));
        assert!(!l.inflight["a/ch0"].headless, "no fetch of its own");
        assert!(!watch.stopped(), "the watch's tile is left alone");
        assert!(l.fetches.values().all(|c| c.load(Ordering::Relaxed) == 0));
    }

    #[test]
    fn the_watch_starts_no_tile_while_a_check_fetches_the_camera() {
        let (_rt, mut l) = worker_labeler();
        l.start(event_burst(headless_source()));
        assert!(l.inflight["a/ch0"].headless);
        let tile = || Tile::new(9, "a/ch0".into());
        assert!(
            l.streams.start_watch("a/ch0", tile).is_none(),
            "fetch running"
        );
        l.forget_device("a/");
        assert!(l.streams.start_watch("a/ch0", tile).is_some());
    }

    #[test]
    fn an_events_fetch_cancels_a_test_that_fetches_the_same_camera() {
        let (_rt, mut l) = worker_labeler();
        l.test(
            "a/ch0".into(),
            headless_source(),
            CheckConfig::preset(Preset::Normal),
        );
        let test_cancel = l.tests["a/ch0"].cancel.clone();
        assert_eq!(l.test_state("a/ch0"), Some(&TestState::Running));
        l.start(event_burst(headless_source()));
        assert!(test_cancel.load(Ordering::Relaxed), "the test gave way");
        assert_eq!(
            l.test_state("a/ch0"),
            Some(&TestState::Failed("cancelled by an event".into()))
        );
        assert!(l.tests.is_empty());
        assert!(l.inflight["a/ch0"].headless, "the event runs");
    }

    #[test]
    fn an_event_gets_the_slot_its_cancelled_test_frees() {
        let (rt, mut l) = worker_labeler();
        l.test(
            "a/ch0".into(),
            headless_source(),
            CheckConfig::preset(Preset::Normal),
        );
        // The device's other slot: another camera's check.
        let counter = l.fetches["a"].clone();
        let other = Slot::take(&counter).expect("the second slot");
        assert!(Slot::take(&counter).is_none(), "the device is at its limit");
        l.start(event_burst(headless_source()));
        assert!(l.failed.is_empty(), "not answered busy at once");
        assert!(l.inflight["a/ch0"].headless, "the event is under way");
        // The event task must not touch the network once it has its slot.
        l.inflight["a/ch0"].cancel.store(true, Ordering::Relaxed);
        rt.block_on(async {
            tokio::time::sleep(Duration::from_millis(300)).await;
        });
        let busy =
            l.rx.try_iter()
                .any(|m| matches!(m, Msg::Done { result: Err(w), .. } if w == "busy"));
        assert!(
            !busy,
            "the event waited for the test's slot instead of failing"
        );
        drop(other);
        assert_eq!(counter.load(Ordering::Relaxed), 0, "every slot given back");
    }

    #[test]
    fn an_event_is_still_busy_when_no_cancelled_test_frees_a_slot() {
        let (_rt, mut l) = worker_labeler();
        let counter = l.fetches.entry("a".into()).or_default().clone();
        let (_x, _y) = (Slot::take(&counter), Slot::take(&counter));
        l.start(event_burst(headless_source()));
        assert!(l.inflight.is_empty(), "answered at once, nothing in flight");
        assert_eq!(l.failed, vec![("a/ch0".to_owned(), 1, "busy")]);
    }

    #[test]
    fn fetch_slots_are_limited_per_device() {
        let counter = Arc::new(AtomicUsize::new(0));
        let a = Slot::take(&counter).unwrap();
        let _b = Slot::take(&counter).unwrap();
        assert!(Slot::take(&counter).is_none());
        drop(a);
        assert!(Slot::take(&counter).is_some());
    }

    #[test]
    fn a_check_keeps_to_pictures_of_one_shape() {
        let sized = |t_ms, width, height| Shot {
            t_ms,
            frame: Arc::new(Frame {
                width,
                height,
                y: Vec::new(),
                uv: Vec::new(),
                color: video::ColorSpace::Bt709,
                full_range: false,
                pts_us: None,
                hw: false,
            }),
        };
        let times = |shots: &[Shot]| shots.iter().map(|s| s.t_ms).collect::<Vec<_>>();
        // The tile went from a 4:3 stream to a 16:9 one.
        let mut s = vec![
            sized(-500, 640, 480),
            sized(0, 640, 360),
            sized(500, 1920, 1080),
        ];
        one_shape(&mut s);
        assert_eq!(
            times(&s),
            [0, 500],
            "the same picture in another size is fine"
        );
        // Too little would be left: better all than none.
        let mut s = vec![sized(-500, 640, 480), sized(0, 640, 360)];
        one_shape(&mut s);
        assert_eq!(times(&s), [-500, 0]);
    }

    #[test]
    fn a_picture_is_dated_when_it_was_taken() {
        let info = |t_ms| detect::FrameInfo {
            t_ms,
            width: 4,
            height: 4,
            ms: 1,
            crops: 0,
        };
        let report = |best_frame| CheckReport {
            found: vec![],
            boxes: vec![],
            frames: vec![info(-1000), info(0), info(2000)],
            best_frame,
            stopped_early: false,
        };
        // Judged 3 s after the capture began.
        assert_eq!(taken(&report(2), 3000, 100), 99);
        assert_eq!(taken(&report(1), 3000, 100), 97);
        assert_eq!(taken(&report(0), 3000, 100), 96);
    }
}
