//! "Always watch": nvrlink looks for movement on a camera itself, for cameras whose own
//! motion trigger misses (#11 follow-up). It only ever *triggers checks*: the detector still
//! decides what is in the picture, and no plain Motion alert comes from here.
//!
//! One task per watched camera samples its sub-stream picture 5 times a second, compares it
//! with a slowly learning brightness model ([`detect::Background`]) and turns the result into
//! movement start and end ([`detect::MotionGate`]). The app feeds those to the label merger.
//!
//! The picture comes from the camera's running tile when there is one (a tap on its decoder:
//! no extra stream), else from a long-lived headless sub-stream tile that this module starts
//! and stops. That tile is also what a check of the camera reads from (see
//! [`Watcher::tile`]), and [`Streams`] keeps the watch's tile and a check's own fetch from
//! ever running together, so the recorder never sees two streams on one preview handle.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use detect::Luma;
use detect::motion::{Background, MotionGate};
use video::HwMode;

use crate::layout::ChannelKey;
use crate::pipeline::{self, LiveOpts, Repaint, Source, Tile};
use crate::streams::Streams;

/// Most cameras watched per device (a recorder serves few streams).
pub const MAX_WATCH_PER_DEVICE: usize = 4;
/// Samples per second (every 200 ms).
const SAMPLE_EVERY: Duration = Duration::from_millis(200);
/// How long the CPU figure averages over.
const CPU_WINDOW: Duration = Duration::from_secs(3);
/// Without a new picture this long, movement counts as ended: the stream stalled and its
/// end would otherwise never come.
const STALL_AFTER: Duration = Duration::from_secs(4);
/// Wait before a stopped headless watch tile is started again.
const RESTART_AFTER: Duration = Duration::from_secs(5);
/// Ids of headless watch tiles; apart from the labeler's headless ids (1 << 33) and real ones.
const WATCH_TILE_ID: u64 = 1 << 34;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A camera to watch and where its picture can come from.
pub struct Want {
    pub key: ChannelKey,
    /// The camera's running tile, if one is.
    pub tile: Option<Arc<Tile>>,
    /// How to fetch its sub-stream when no tile runs (`None`: can't, e.g. an offline clip).
    pub headless: Option<LiveOpts>,
    /// Keep the headless tile's pre-event ring on.
    pub pre_event: bool,
}

/// A movement start (`true`) or end of a watched camera.
pub struct Moved {
    pub key: ChannelKey,
    pub active: bool,
}

/// What the app can change about a running watch, shared with its task.
struct Control {
    cancel: AtomicBool,
    /// The camera's running tile, refreshed every frame by [`Watcher::sync`].
    shown: Mutex<Option<Arc<Tile>>>,
    headless: Mutex<Option<LiveOpts>>,
    pre_event: AtomicBool,
    /// The headless watch tile, while one runs (checks read from it).
    own: Mutex<Option<Arc<Tile>>>,
    /// Cost so far, in cores, as `f32` bits (see [`Watcher::cpu`]).
    cpu: AtomicU32,
}

/// Owner of the watch tasks; lives in the app and is driven from the UI thread.
pub struct Watcher {
    rt: tokio::runtime::Handle,
    repaint: Repaint,
    tx: Sender<Moved>,
    rx: Receiver<Moved>,
    streams: Streams,
    tasks: HashMap<ChannelKey, Arc<Control>>,
    next_tile: u64,
}

impl Watcher {
    /// `streams` is shared with the labeler, so the two never stream one camera at once.
    pub fn new(rt: tokio::runtime::Handle, repaint: Repaint, streams: Streams) -> Self {
        let (tx, rx) = channel();
        Self {
            rt,
            repaint,
            tx,
            rx,
            streams,
            tasks: HashMap::new(),
            next_tile: 0,
        }
    }

    /// Makes the running watches match `wanted` (every frame; cheap when nothing changed).
    /// A camera no longer wanted stops, together with its headless tile.
    pub fn sync(&mut self, wanted: Vec<Want>) {
        self.tasks.retain(|key, c| {
            let keep = wanted.iter().any(|w| &w.key == key);
            if !keep {
                c.cancel.store(true, Ordering::Relaxed);
            }
            keep
        });
        for w in wanted {
            if let Some(c) = self.tasks.get(&w.key) {
                *lock(&c.shown) = w.tile;
                *lock(&c.headless) = w.headless;
                c.pre_event.store(w.pre_event, Ordering::Relaxed);
                continue;
            }
            let c = Arc::new(Control {
                cancel: AtomicBool::new(false),
                shown: Mutex::new(w.tile),
                headless: Mutex::new(w.headless),
                pre_event: AtomicBool::new(w.pre_event),
                own: Mutex::new(None),
                cpu: AtomicU32::new(0),
            });
            self.tasks.insert(w.key.clone(), c.clone());
            self.next_tile += 1;
            let first_tile = WATCH_TILE_ID + self.next_tile * 1000;
            let (tx, repaint, rt) = (self.tx.clone(), self.repaint.clone(), self.rt.clone());
            let streams = self.streams.clone();
            self.rt
                .spawn(watch_task(w.key, c, first_tile, tx, repaint, rt, streams));
        }
    }

    /// Movement starts and ends seen since the last call.
    pub fn poll(&mut self) -> Vec<Moved> {
        self.rx.try_iter().collect()
    }

    /// The headless tile watching `key`, if one runs: a check should read from it.
    pub fn tile(&self, key: &str) -> Option<Arc<Tile>> {
        let c = self.tasks.get(key)?;
        lock(&c.own).clone().filter(|t| !t.stopped())
    }

    /// What watching `key` costs, in cores (0.05 = 5 % of one), averaged over a few seconds;
    /// `None` when it isn't watched.
    pub fn cpu(&self, key: &str) -> Option<f32> {
        self.tasks
            .get(key)
            .map(|c| f32::from_bits(c.cpu.load(Ordering::Relaxed)))
    }

    /// How many cameras are watched.
    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.tasks.len()
    }

    /// Stops every watch (labels off, sign-out).
    pub fn stop_all(&mut self) {
        for c in self.tasks.values() {
            c.cancel.store(true, Ordering::Relaxed);
        }
        self.tasks.clear();
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop_all();
    }
}

/// Stops a headless watch tile however its task ends (also when the runtime drops it).
struct StopOnDrop(Arc<Control>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if let Some(t) = lock(&self.0.own).take() {
            t.stop();
        }
    }
}

/// The detector-free movement test over a camera's frames.
struct Sampler {
    background: Background,
    gate: MotionGate,
    began: Instant,
    /// Whether the last verdict was "movement" (its end is still owed).
    active: bool,
    /// When the last picture arrived.
    last_frame: Instant,
}

impl Sampler {
    fn new() -> Self {
        Self {
            background: Background::new(),
            gate: MotionGate::new(),
            began: Instant::now(),
            active: false,
            last_frame: Instant::now(),
        }
    }

    /// Starts the model over (the picture source changed). `Some(false)` when movement was
    /// open: its end must be sent now, since the old source will never deliver it.
    fn restart(&mut self) -> Option<bool> {
        let was_active = self.active;
        *self = Self::new();
        was_active.then_some(false)
    }

    /// `Some(false)` when movement is open but no picture came for [`STALL_AFTER`] before
    /// `now`; the model starts over, as the stream may resume on a different scene.
    fn stalled(&mut self, now: Instant) -> Option<bool> {
        (self.active && now.duration_since(self.last_frame) >= STALL_AFTER)
            .then(|| self.restart())
            .flatten()
    }

    /// One picture's verdict: `Some(true)` movement began, `Some(false)` it ended.
    fn feed(&mut self, frame: &video::Frame) -> Option<bool> {
        let luma = Luma::new(
            frame.width,
            frame.height,
            frame.width as usize,
            Cow::Borrowed(&frame.y),
        );
        self.last_frame = Instant::now();
        let changed = self.background.update(&luma);
        let t_ms = self.began.elapsed().as_millis() as i64;
        let verdict = self.gate.feed(changed, t_ms);
        if let Some(start) = verdict {
            self.active = start;
        }
        verdict
    }
}

/// Watches one camera until cancelled.
async fn watch_task(
    key: ChannelKey,
    c: Arc<Control>,
    first_tile: u64,
    tx: Sender<Moved>,
    repaint: Repaint,
    rt: tokio::runtime::Handle,
    streams: Streams,
) {
    let _stop = StopOnDrop(c.clone());
    let mut sampler = Sampler::new();
    // The tile being tapped, its tap, and the last frame number seen.
    let mut tapped: Option<(Arc<Tile>, pipeline::Tap)> = None;
    let mut seen = 0;
    let (mut busy, mut window) = (Duration::ZERO, Instant::now());
    let (mut tile_id, mut next_try) = (first_tile, Instant::now());
    let send = |active: bool| {
        let _ = tx.send(Moved {
            key: key.clone(),
            active,
        });
        repaint();
    };
    loop {
        if c.cancel.load(Ordering::Relaxed) {
            if sampler.restart().is_some() {
                send(false);
            }
            return;
        }
        let shown = lock(&c.shown).clone().filter(|t| !t.stopped());
        // The own tile exists only while no shown one does.
        let own = if shown.is_some() {
            if let Some(t) = lock(&c.own).take() {
                t.stop();
            }
            None
        } else {
            let mut own = lock(&c.own);
            if own.as_ref().is_none_or(|t| t.stopped()) && Instant::now() >= next_try {
                *own = None;
                match lock(&c.headless).clone() {
                    None => next_try = Instant::now() + RESTART_AFTER,
                    Some(opts) => {
                        // A check's fetch of this camera in flight (or winding down) holds
                        // the stream: ask again next sample, never start a second one.
                        let started = streams.start_watch(&key, || Tile::new(tile_id, key.clone()));
                        if let Some(tile) = started {
                            tile_id += 1;
                            // Never drawn: no repaint per frame.
                            let quiet: Repaint = Arc::new(|| {});
                            let source = Source::Live(opts);
                            pipeline::spawn(tile.clone(), source, HwMode::Off, quiet, &rt);
                            *own = Some(tile);
                            next_try = Instant::now() + RESTART_AFTER;
                        }
                    }
                }
            }
            own.clone()
        };
        let source = shown.or(own);
        if let Some(t) = &source {
            t.set_preroll(c.pre_event.load(Ordering::Relaxed));
        }
        if tapped
            .as_ref()
            .is_none_or(|(t, _)| source.as_ref().is_none_or(|s| !Arc::ptr_eq(s, t)))
        {
            // A different picture source (or none): start the model over, and end movement
            // the old source can no longer end.
            tapped = source.as_ref().map(|t| (t.clone(), t.tap()));
            if sampler.restart().is_some() {
                log::info!("watch: motion end on {key} (picture source changed)");
                send(false);
            }
            seen = 0;
        }
        let began = Instant::now();
        if let Some((_, tap)) = &tapped
            && let Some((seq, frame)) = tap.latest()
            && seq != seen
        {
            seen = seq;
            if let Some(start) = sampler.feed(&frame) {
                log::info!(
                    "watch: motion {} on {key}",
                    if start { "start" } else { "end" }
                );
                send(start);
            }
        } else if sampler.stalled(Instant::now()).is_some() {
            log::info!("watch: motion end on {key} (no pictures)");
            send(false);
        }
        busy += began.elapsed();
        if window.elapsed() >= CPU_WINDOW {
            // Our sampling plus decoding, if the watch has its own stream.
            let decode = lock(&c.own)
                .as_ref()
                .map_or(0.0, |t| t.status().decode_load);
            let cores = busy.as_secs_f32() / window.elapsed().as_secs_f32() + decode;
            c.cpu.store(cores.to_bits(), Ordering::Relaxed);
            (busy, window) = (Duration::ZERO, Instant::now());
        }
        tokio::time::sleep(SAMPLE_EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watcher() -> (tokio::runtime::Runtime, Watcher) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let repaint: Repaint = Arc::new(|| {});
        let w = Watcher::new(rt.handle().clone(), repaint, Streams::default());
        (rt, w)
    }

    fn want(key: &str) -> Want {
        Want {
            key: key.into(),
            tile: None,
            headless: None,
            pre_event: true,
        }
    }

    #[test]
    fn sync_starts_and_stops_watches_to_match_the_wanted_cameras() {
        let (_rt, mut w) = watcher();
        w.sync(vec![want("a/ch0"), want("a/ch1")]);
        assert_eq!(w.count(), 2);
        assert_eq!(w.cpu("a/ch0"), Some(0.0));
        let first = w.tasks["a/ch0"].clone();
        w.sync(vec![want("a/ch0")]);
        assert_eq!(w.count(), 1);
        assert!(
            Arc::ptr_eq(&first, &w.tasks["a/ch0"]),
            "kept, not restarted"
        );
        assert!(w.cpu("a/ch1").is_none());
        w.sync(Vec::new());
        assert_eq!(w.count(), 0);
    }

    #[test]
    fn a_dropped_watcher_cancels_its_tasks() {
        let (_rt, mut w) = watcher();
        w.sync(vec![want("a/ch0")]);
        let c = w.tasks["a/ch0"].clone();
        drop(w);
        assert!(c.cancel.load(Ordering::Relaxed));
    }

    /// A frame of `w` x `h` with a bright square `size` wide at (x, 40).
    fn frame_with_square(x: usize, size: usize) -> video::Frame {
        let (w, h) = (160usize, 90usize);
        let mut y = vec![60u8; w * h];
        for row in 40..40 + size {
            for col in x..x + size {
                y[row * w + col] = 220;
            }
        }
        video::Frame {
            width: w as u32,
            height: h as u32,
            y,
            uv: vec![128; w * h / 2],
            color: video::ColorSpace::Bt709,
            full_range: false,
            pts_us: None,
            hw: false,
        }
    }

    #[test]
    fn the_sampler_reports_movement_start_then_end() {
        let mut s = Sampler::new();
        let still = frame_with_square(10, 0);
        for _ in 0..10 {
            assert_eq!(s.feed(&still), None, "a still scene is quiet");
        }
        let mut started = false;
        for i in 0..6 {
            started |= s.feed(&frame_with_square(10 + i * 12, 20)) == Some(true);
        }
        assert!(started, "a square moving across starts a motion");
    }

    /// A sampler with movement open.
    fn moving_sampler() -> Sampler {
        let mut s = Sampler::new();
        for _ in 0..10 {
            s.feed(&frame_with_square(10, 0));
        }
        for i in 0..6 {
            s.feed(&frame_with_square(10 + i * 12, 20));
        }
        assert!(s.active, "movement is open");
        s
    }

    #[test]
    fn a_source_change_in_the_middle_of_movement_delivers_the_end() {
        let mut s = moving_sampler();
        assert_eq!(s.restart(), Some(false));
        assert!(!s.active, "nothing owed after the restart");
        assert_eq!(s.restart(), None, "an idle sampler owes no end");
    }

    #[test]
    fn a_stalled_stream_ends_the_movement_once() {
        let mut s = moving_sampler();
        let soon = s.last_frame + STALL_AFTER / 2;
        assert_eq!(s.stalled(soon), None, "a short gap is fine");
        let late = s.last_frame + STALL_AFTER;
        assert_eq!(s.stalled(late), Some(false));
        assert_eq!(s.stalled(late), None, "the end is sent only once");
    }
}
