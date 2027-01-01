//! Event clips kept on this computer (#10): the events in the playback list are downloaded in
//! the background, and one that is picked plays from disk at once (`pipeline::from_disk`).
//! Off until the user turns it on. The files are `cache`'s.
//!
//! A download must never be in the way. One task does them all, one short request at a time
//! with a rest in between, and only while the gate is open. The app opens it every frame that
//! nothing else needs the recorder (see [`Busy`]) and shuts it the moment something does: the
//! request under way is then stopped on the recorder, and goes on later where it was.
//!
//! Times: an event's are display seconds (see `clock`), a clip's are Unix ms. A clip goes by
//! the UTC offset its device had, which is part of its name ([`clip_key`]): with another one,
//! the device's list means other times, and the clip isn't found any more.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bc::bc_protocol::{BcCamera, StreamKind};
use eframe::egui;
use tokio::sync::{mpsc, watch};
use video::Codec;

use crate::cache::{self, Cache, ClipKey, ClipReader, ClipWriter, Outcome};
use crate::clock::FrameClock;
use crate::fetch::{self, Item, Positions};
use crate::layout::ChannelKey;
use crate::pipeline::{self, LiveOpts, LoginGuard, Repaint};

/// Footage kept before and after an event, in seconds.
const PAD: i64 = 5;
/// Of a longer event, this much is kept; the recorder plays the rest.
const LONGEST: i64 = 120;
/// An event is left alone until it is over for this long: the recorder lists footage some time
/// after writing it.
const SETTLED: i64 = 60;
/// Recordings that follow on within this many seconds are one stretch of footage.
const JOIN: i64 = 5;
/// Footage asked for in one request, in seconds.
const STEP: i64 = 30;
/// The gate has to be open this long before a request: playback has settled by then.
const CALM: Duration = Duration::from_secs(2);
/// The shortest rest between two requests; else as long as the last one took.
const REST: Duration = Duration::from_secs(1);
/// How long a request that was just sent may still take to be answered when something else
/// needs the recorder: the answer must not come in the middle of another one's set-up.
const ANSWER: Duration = Duration::from_millis(1_500);
/// Tries for one event, and the wait after the first failure (doubled after each).
const TRIES: u32 = 3;
const RETRY: Duration = Duration::from_secs(60);
/// What HD footage takes, in bytes a second, until some has been seen.
const GUESS: u64 = 1_000_000;
/// More than this without a key frame is not a stream to keep.
const GOP_BYTES: usize = 64 << 20;

/// Sizes offered in Settings, in GB.
pub const SIZES: [u32; 6] = [1, 2, 5, 10, 20, 50];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An event of the list: its camera, start and end (display seconds).
pub type EventId = (ChannelKey, i64, i64);

/// Where a clip comes from.
#[derive(Clone)]
pub enum Source {
    Recorder(LiveOpts),
    /// A test clip, over and over (`NVRLINK_FAKE_PLAYBACK`).
    Sample {
        es: PathBuf,
        index: PathBuf,
        codec: Codec,
    },
}

/// An event whose clip is wanted. Times are display seconds.
#[derive(Clone)]
pub struct Want {
    pub id: EventId,
    source: Source,
    stream: StreamKind,
    /// The footage to keep.
    get: (i64, i64),
    /// What a clip has to cover to count as this event's: a little less, as footage starts and
    /// ends at a frame, not at the second the recorder lists.
    need: (i64, i64),
    /// The recordings it is in.
    recordings: Vec<(i64, i64)>,
}

impl Want {
    /// What to keep of the event `id`, of the camera's `recordings` (start, end) as far as they
    /// are listed. `None` when none has it, or it is too recent at `now`.
    pub fn new(
        id: EventId,
        recordings: &[(i64, i64)],
        mut source: Source,
        stream: StreamKind,
        now: i64,
    ) -> Option<Self> {
        // (What a session has is the stream its live view starts with.)
        if let Source::Recorder(o) = &mut source {
            o.stream = stream;
        }
        let (_, start, end) = id;
        let end = end.clamp(start, start + LONGEST);
        // The stretch of footage it is in. Never more: the seconds before can be the end of
        // another event's clip.
        let mut all = recordings.to_vec();
        all.sort_unstable();
        let mut stretch: Option<(i64, i64)> = None;
        for (a, b) in all {
            match &mut stretch {
                Some((_, e)) if a <= *e + JOIN => *e = b.max(*e),
                // It is in this one (an event's own times can be a little off).
                Some((_, e)) if *e + JOIN >= start => break,
                _ => stretch = Some((a, b)),
            }
        }
        let (first, last) = stretch.filter(|(a, b)| *a <= end + JOIN && start <= b + JOIN)?;
        let get = ((start - PAD).max(first), (end + PAD).min(last));
        if get.1 <= get.0 || get.1 + SETTLED > now {
            return None;
        }
        let middle = (get.0 + get.1) / 2;
        let need = (
            start.max(get.0 + 2).min(middle),
            end.min(get.1 - 3).max(middle),
        );
        Some(Self {
            id,
            source,
            stream,
            get,
            need,
            recordings: recordings
                .iter()
                .copied()
                .filter(|(a, b)| *a <= get.1 && get.0 <= *b)
                .collect(),
        })
    }

    fn clip(&self) -> ClipKey {
        let offset = match &self.source {
            Source::Recorder(o) => o.guard.offset().unwrap_or(0),
            Source::Sample { .. } => 0,
        };
        clip_key(&self.id.0, self.stream, offset)
    }

    fn need_unix(&self) -> (i64, i64) {
        let zone = crate::clock::display_offset();
        (self.need.0 - zone, self.need.1 - zone)
    }

    fn size_in(&self, cache: &Cache) -> Option<u64> {
        let (a, b) = self.need_unix();
        cache.size_of(&self.clip(), a, b)
    }
}

/// What a clip is kept under: see the module docs.
fn clip_key(camera: &str, stream: StreamKind, offset: i64) -> ClipKey {
    ClipKey {
        camera: format!("{camera}@{offset}"),
        stream,
    }
}

/// An event to play from disk.
#[derive(Clone)]
pub struct Pick {
    cache: Cache,
    clip: ClipKey,
    /// Unix seconds.
    need: (i64, i64),
    sample: bool,
}

impl Pick {
    /// Its clip, if that has footage from `from` (display seconds) on.
    pub async fn open(&self, from: i64) -> Option<ClipReader> {
        let from = from - crate::clock::display_offset();
        let pick = self.clone();
        let task = tokio::task::spawn_blocking(move || {
            let (a, b) = pick.need;
            let clip = pick.cache.open_clip(&pick.clip, a, b)?;
            let (first, last) = clip.span();
            // (It can start a moment after the second the recorder lists.)
            (first - 2..last).contains(&from).then_some(clip)
        });
        task.await.ok().flatten()
    }

    #[cfg(test)]
    pub fn of(cache: Cache, clip: ClipKey, need: (i64, i64), sample: bool) -> Self {
        Self {
            cache,
            clip,
            need,
            sample,
        }
    }

    #[cfg(test)]
    pub fn delete(&self) {
        self.cache.remove_cameras(|_| true);
    }

    /// A test clip: there is nothing to go on from when it ends.
    pub fn no_recorder(&self) -> bool {
        self.sample
    }
}

/// What the app is doing that a download would be in the way of.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Busy {
    /// Playback isn't shown, or its lists are still loading.
    pub away: bool,
    /// A seek is loading, or a camera is being set up.
    pub starting: bool,
    /// A clip is being saved or waits for that.
    pub saving: bool,
    /// Cameras that play from a recorder right now.
    pub playing: usize,
    /// Faster than 1×.
    pub fast: bool,
}

impl Busy {
    /// Whether a download may run. Beside one camera at 1× it may: a recorder has few playback
    /// slots and only so much speed, but more than that.
    pub fn leaves_room(self) -> bool {
        !self.away
            && !self.starting
            && !self.saving
            && (self.playing == 0 || (self.playing == 1 && !self.fast))
    }
}

/// What Settings shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Usage {
    pub bytes: u64,
    pub clips: usize,
    pub dir: Option<PathBuf>,
    /// There is no folder it can use.
    pub failed: bool,
}

enum Command {
    /// Open the folder (made if it isn't there), with this cap in bytes.
    Open(u64),
    Cap(u64),
    /// Delete the clips of a device (key prefix).
    Forget(String),
    /// Delete those of every other device.
    Only(Vec<String>),
    Clear,
    /// Let go of the download under way and its unfinished file.
    Drop,
}

#[derive(Default)]
enum Store {
    #[default]
    Closed,
    Open(Cache),
    Failed,
}

/// Shared with the task.
struct Shared {
    dir: Option<PathBuf>,
    store: Mutex<Store>,
    /// Most wanted first.
    wants: Mutex<Vec<Want>>,
    gate: watch::Sender<bool>,
    repaint: Repaint,
}

impl Shared {
    fn cache(&self) -> Option<Cache> {
        match &*lock(&self.store) {
            Store::Open(c) => Some(c.clone()),
            _ => None,
        }
    }

    /// Resolves when the gate is shut (at once if it is).
    async fn shut(&self) {
        let _ = self.gate.subscribe().wait_for(|open| !open).await;
    }

    /// Resolves once the gate has been open for `long` without a break.
    async fn calm(&self, long: Duration) {
        let mut gate = self.gate.subscribe();
        loop {
            let _ = gate.wait_for(|open| *open).await;
            tokio::select! {
                biased;
                _ = gate.wait_for(|open| !open) => {}
                _ = tokio::time::sleep(long) => return,
            }
        }
    }
}

/// The app's side.
pub struct EventClips {
    shared: Arc<Shared>,
    commands: mpsc::UnboundedSender<Command>,
    on: bool,
    /// The cap last asked for, once the folder is opened.
    cap: Option<u64>,
    /// The devices listed (key prefixes), see [`EventClips::follow_devices`].
    devices: Vec<String>,
    /// Looked whether there is a folder from before.
    looked: bool,
    /// When the list was last gone through.
    planned: Option<Instant>,
}

impl EventClips {
    /// `dir`: where the clips are kept (`None`: no place for them). Nothing is opened or made
    /// yet.
    pub fn new(rt: &tokio::runtime::Handle, repaint: Repaint, dir: Option<PathBuf>) -> Self {
        let shared = Arc::new(Shared {
            dir,
            store: Mutex::default(),
            wants: Mutex::default(),
            gate: watch::Sender::new(false),
            repaint,
        });
        let (commands, rx) = mpsc::unbounded_channel();
        rt.spawn(work(shared.clone(), rx));
        Self {
            shared,
            commands,
            on: false,
            cap: None,
            devices: Vec::new(),
            looked: false,
            planned: None,
        }
    }

    fn send(&self, c: Command) {
        // What is under way ends first.
        self.step_aside();
        let _ = self.commands.send(c);
    }

    /// Follow the settings. The folder is opened when it is needed: also while this is off, if
    /// there is one, so that what is in it can be seen and deleted.
    pub fn configure(&mut self, on: bool, gb: u32) {
        let cap = u64::from(gb.clamp(SIZES[0], SIZES[SIZES.len() - 1])) * 1_000_000_000;
        if on != self.on {
            self.on = on;
            self.planned = None;
            if !on {
                lock(&self.shared.wants).clear();
                self.send(Command::Drop);
            }
        }
        if self.cap.is_none() {
            let first = !std::mem::replace(&mut self.looked, true);
            let there = || self.shared.dir.as_ref().is_some_and(|d| d.is_dir());
            if on || (first && there()) {
                self.cap = Some(cap);
                self.send(Command::Open(cap));
            }
        } else if self.cap != Some(cap) {
            self.cap = Some(cap);
            self.send(Command::Cap(cap));
        }
    }

    /// Whether it is time to go through the list again (once a second).
    pub fn plan_due(&mut self) -> bool {
        let due = self.on
            && self
                .planned
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
        if due {
            self.planned = Some(Instant::now());
        }
        due
    }

    /// The events listed now, most wanted first. Returns those whose clip is here.
    pub fn plan(&self, wants: Vec<Want>) -> HashSet<EventId> {
        let here = self.shared.cache().map_or_else(HashSet::new, |cache| {
            let here = wants.iter().filter(|w| w.size_in(&cache).is_some());
            here.map(|w| w.id.clone()).collect()
        });
        *lock(&self.shared.wants) = wants;
        here
    }

    /// Let downloads run, or not.
    pub fn allow(&self, busy: Busy) {
        let open = self.on && busy.leaves_room();
        self.shared.gate.send_if_modified(|g| {
            let changed = *g != open;
            *g = open;
            changed
        });
    }

    /// Something needs the recorder now: stop at once. (Until the next [`EventClips::allow`].)
    pub fn step_aside(&self) {
        self.allow(Busy {
            away: true,
            ..Busy::default()
        });
    }

    /// The picked event `id`, if its clip is here and may stand in for `stream` at this speed.
    ///
    /// An HD clip also plays where the camera would show SD (a small tile), but not faster than
    /// 1×: there SD is what keeps up. `id` is only wanted in SD when the user wants SD alone.
    pub fn pick(&self, id: &EventId, stream: StreamKind, speed: u32) -> Option<Pick> {
        if !self.on {
            return None;
        }
        let wants = lock(&self.shared.wants);
        let w = wants.iter().find(|w| w.id == *id)?;
        if w.stream != stream && !(w.stream == StreamKind::Main && speed <= 1) {
            return None;
        }
        let cache = self.shared.cache()?;
        w.size_in(&cache)?;
        Some(Pick {
            clip: w.clip(),
            need: w.need_unix(),
            sample: matches!(w.source, Source::Sample { .. }),
            cache,
        })
    }

    /// Delete the clips of a device (key prefix): it was removed, or its times changed.
    pub fn forget_device(&self, prefix: &str) {
        lock(&self.shared.wants).retain(|w| !w.id.0.starts_with(prefix));
        if self.cap.is_some() {
            self.send(Command::Forget(prefix.to_owned()));
        }
    }

    /// Delete the clips of devices that aren't among these (removed while the folder couldn't
    /// be reached, say).
    pub fn only_devices(&self, prefixes: Vec<String>) {
        if self.cap.is_some() {
            self.send(Command::Only(prefixes));
        }
    }

    /// The devices listed now (key prefixes): the clips of one that isn't any more are deleted.
    pub fn follow_devices(&mut self, now: Vec<String>) {
        for gone in std::mem::take(&mut self.devices) {
            if !now.contains(&gone) {
                self.forget_device(&gone);
            }
        }
        self.devices = now;
    }

    pub fn clear(&self) {
        if self.cap.is_some() {
            self.send(Command::Clear);
        }
    }

    pub fn usage(&self) -> Usage {
        let mut u = Usage {
            dir: self.shared.dir.clone(),
            failed: self.shared.dir.is_none(),
            ..Usage::default()
        };
        match &*lock(&self.shared.store) {
            Store::Closed => {}
            Store::Open(c) => (u.bytes, u.clips) = c.usage(),
            Store::Failed => u.failed = true,
        }
        u
    }
}

// ---- The task ---------------------------------------------------------------------------

/// How an event's download went so far.
#[derive(Clone, Copy)]
struct Failed {
    times: u32,
    again: Instant,
}

/// What the task remembers between requests.
#[derive(Default)]
struct Progress {
    job: Option<Job>,
    failed: HashMap<EventId, Failed>,
    /// Bytes and seconds of footage kept so far, to guess what the next one takes.
    seen: (u64, u64),
}

async fn work(shared: Arc<Shared>, mut commands: mpsc::UnboundedReceiver<Command>) {
    let mut p = Progress::default();
    let mut rest = REST;
    loop {
        tokio::select! {
            biased;
            c = commands.recv() => {
                let Some(c) = c else { return };
                // An unfinished clip may be one of those to delete.
                p.job = None;
                obey(&shared, c).await;
                (shared.repaint)();
            }
            _ = shared.calm(CALM.max(rest)) => {
                let began = Instant::now();
                step(&shared, &mut p).await;
                rest = REST.max(began.elapsed());
            }
        }
    }
}

async fn obey(shared: &Arc<Shared>, c: Command) {
    let shared = shared.clone();
    let done = tokio::task::spawn_blocking(move || {
        let cache = shared.cache();
        match (c, cache) {
            (Command::Open(cap), None) => {
                let opened = Cache::open_at(shared.dir.clone(), cap);
                *lock(&shared.store) = match opened {
                    Some(c) => {
                        // A smaller cap than last time.
                        c.set_cap(cap);
                        Store::Open(c)
                    }
                    None => Store::Failed,
                };
            }
            (Command::Open(cap) | Command::Cap(cap), Some(c)) => c.set_cap(cap),
            (Command::Forget(prefix), Some(c)) => c.remove_cameras(|k| k.starts_with(&prefix)),
            (Command::Only(all), Some(c)) => {
                c.remove_cameras(|k| !all.iter().any(|p| k.starts_with(p)));
            }
            (Command::Clear, Some(c)) => c.remove_cameras(|_| true),
            (Command::Drop, _) | (_, None) => {}
        }
    });
    let _ = done.await;
}

/// The next event to download: the most wanted one that isn't here, unless the clips of the
/// events listed fill the cap already. (More would only push each other out, over and over.)
fn choose(wants: &[Want], cache: &Cache, p: &Progress) -> Option<Want> {
    let now = Instant::now();
    let held: u64 = wants.iter().filter_map(|w| w.size_in(cache)).sum();
    let next = wants.iter().find(|w| {
        let may = p
            .failed
            .get(&w.id)
            .is_none_or(|f| f.times < TRIES && now >= f.again);
        may && w.size_in(cache).is_none()
    })?;
    let secs = u64::try_from(next.get.1 - next.get.0).unwrap_or(0);
    let rate = match p.seen {
        (_, 0) => GUESS,
        (bytes, secs) => bytes / secs,
    };
    (held + secs * rate <= cache.cap()).then(|| next.clone())
}

/// Do one request of the download under way, or of the next one.
async fn step(shared: &Shared, p: &mut Progress) {
    let Some(cache) = shared.cache() else { return };
    let wants = lock(&shared.wants).clone();
    // Another day is looked at now: what was started isn't wanted any more.
    p.job.take_if(|j| !wants.iter().any(|w| w.id == j.want.id));
    let mut job = match p.job.take() {
        Some(j) => j,
        None => match choose(&wants, &cache, p) {
            Some(want) => Job::new(want),
            None => return,
        },
    };
    let id = job.want.id.clone();
    match job.request(shared, &cache).await {
        Ok(false) => p.job = Some(job),
        Ok(true) => match job.want.size_in(&cache) {
            Some(bytes) => {
                p.failed.remove(&id);
                p.seen.0 += bytes;
                p.seen.1 += u64::try_from(job.want.get.1 - job.want.get.0).unwrap_or(0);
                log::debug!("event clip kept ({} kB)", bytes / 1000);
                (shared.repaint)();
            }
            None => fail(p, id, "it lacks a part of the event"),
        },
        Err(e) => fail(p, id, &format!("{e:#}")),
    }
}

fn fail(p: &mut Progress, id: EventId, why: &str) {
    let times = p.failed.get(&id).map_or(0, |f| f.times) + 1;
    log::info!("event clip not kept (try {times} of {TRIES}): {why}");
    let again = Instant::now() + RETRY * 2u32.pow(times - 1);
    p.failed.insert(id, Failed { times, again });
}

/// One clip being downloaded.
struct Job {
    want: Want,
    begun: Option<Begun>,
}

/// It has asked the recorder for its clock.
struct Begun {
    /// The device's UTC offset its times were worked out with.
    offset: i64,
    /// Device seconds, like the rest here.
    recordings: Vec<(i64, i64)>,
    pieces: VecDeque<(i64, i64)>,
    /// Of the recording the first piece is in.
    positions: Option<Positions>,
    gops: Gops,
    step: i64,
    writer: ClipWriter,
}

impl Job {
    fn new(want: Want) -> Self {
        Self { want, begun: None }
    }

    /// Ask for the next part. Whether the clip is complete; it isn't when there is more, or the
    /// gate was shut.
    async fn request(&mut self, shared: &Shared, cache: &Cache) -> Result<bool> {
        let o = match &self.want.source {
            Source::Recorder(o) => o.clone(),
            Source::Sample { es, index, codec } => {
                let (es, index, codec) = (es.clone(), index.clone(), *codec);
                let (want, cache) = (self.want.clone(), cache.clone());
                let made = move || write_sample(&want, &cache, &es, &index, codec);
                return tokio::task::spawn_blocking(made).await?.map(|()| true);
            }
        };
        let cam = tokio::select! {
            biased;
            _ = shared.shut() => return Ok(false),
            r = self.ready(&o, cache) => r?,
        };
        let begun = self.begun.as_mut().context("not begun")?;
        if o.guard.offset().unwrap_or(0) != begun.offset {
            bail!("the device's clock was changed");
        }
        if begun.part(shared, &cam, &o.guard, o.stream).await? && begun.pieces.is_empty() {
            let Some(b) = self.begun.take() else {
                return Ok(false);
            };
            if o.guard.offset().unwrap_or(0) != b.offset {
                bail!("the device's clock was changed");
            }
            if b.writer.finish().context("keeping the clip")? == Outcome::Refused {
                bail!("there is no room for it, or no video came");
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// The connection, with everything worked out for the first request.
    async fn ready(&mut self, o: &LiveOpts, cache: &Cache) -> Result<BcCamera> {
        let cam = pipeline::connect(o).await?;
        if self.begun.is_none() {
            let offset = pipeline::device_offset(&o.guard, &cam).await?.unwrap_or(0);
            let shift = pipeline::shift(&o.guard, &cam).await?;
            let there = |(a, b): &(i64, i64)| (a + shift, b + shift);
            let recordings: Vec<_> = self.want.recordings.iter().map(there).collect();
            let (from, to) = there(&self.want.get);
            let pieces = VecDeque::from(fetch::pieces(from, to, &recordings));
            if pieces.is_empty() {
                bail!("there is no recording at that time");
            }
            self.begun = Some(Begun {
                offset,
                recordings,
                pieces,
                positions: None,
                gops: Gops::new(from * 1000, to * 1000 + 999),
                step: STEP,
                writer: cache
                    .writer(clip_key(&self.want.id.0, o.stream, offset))
                    .context("starting the clip")?,
            });
        }
        Ok(cam)
    }
}

impl Begun {
    /// Download one part: all of a short piece, or the next [`STEP`] of it. False when the gate
    /// was shut; what came by then is kept.
    async fn part(
        &mut self,
        shared: &Shared,
        cam: &BcCamera,
        guard: &LoginGuard,
        stream: StreamKind,
    ) -> Result<bool> {
        let Some(&(s, e)) = self.pieces.front() else {
            return Ok(true);
        };
        // Never in the queue for a turn: whoever comes next would wait for this one.
        let Some((_download, turn)) = guard.try_download_turns() else {
            return Ok(false);
        };
        // (Not a request of its own for the last few seconds.)
        let until = if e - s < self.step * 3 / 2 {
            e
        } else {
            s + self.step - 1
        };
        let mut begin = std::pin::pin!(fetch::start(cam, stream, s, until + 1));
        let begun = tokio::select! {
            biased;
            r = &mut begin => Some(r?),
            _ = shared.shut() => tokio::time::timeout(ANSWER, begin).await.ok().transpose()?,
        };
        drop(turn);
        let Some(mut data) = begun else {
            // It may still start.
            cam.stop_download().await;
            return Ok(false);
        };
        let (offset, recordings) = (self.offset, &self.recordings);
        // The same clock for all of a recording: it can have a correction to make.
        let positions = self.positions.get_or_insert_with(|| {
            let recording = fetch::recording_around(recordings, (s, e));
            Positions::new(FrameClock::new(offset, recording, s))
        });
        self.gops.begun = true;
        let mut got_any = false;
        let aside = loop {
            let item = tokio::select! {
                biased;
                _ = shared.shut() => break true,
                i = fetch::next(&mut data, positions, &mut got_any) => i,
            };
            let Some(item) = item else { break false };
            if matches!(&item, Item::Video { pos, .. } if *pos > until * 1000 + 999) {
                break false;
            }
            if let Err(e) = self.gops.push(item).and_then(|ready| {
                ready
                    .into_iter()
                    .try_for_each(|i| write(&mut self.writer, offset, i))
            }) {
                fetch::stop_early(cam, data).await;
                return Err(e);
            }
        };
        if aside {
            fetch::stop_early(cam, data).await;
        } else {
            let _ = data.shutdown().await;
        }
        if !aside && until == e {
            self.pieces.pop_front();
            self.step = STEP;
            let recording = |p| fetch::recording_around(&self.recordings, p);
            match self.pieces.front() {
                Some(next) if recording(*next) == recording((s, e)) => {}
                Some(_) => self.positions = None,
                None => {
                    for i in self.gops.end() {
                        write(&mut self.writer, offset, i)?;
                    }
                }
            }
            return Ok(true);
        }
        let next = self.gops.held_from().map_or(s, |ms| ms.div_euclid(1000));
        let next = next.clamp(s, e);
        if !aside {
            if !got_any {
                bail!("the recorder sent nothing");
            }
            // Key frames further apart than a request is long.
            if next == s {
                self.step *= 2;
            }
        }
        if let Some(first) = self.pieces.front_mut() {
            first.0 = next;
        }
        Ok(!aside)
    }
}

fn write(w: &mut ClipWriter, offset: i64, item: Item) -> Result<()> {
    match item {
        Item::Video {
            data,
            key,
            codec,
            pos,
        } => w.video(codec, key, pos - offset * 1000, &data),
        Item::Audio { codec, data, near } => w.audio(codec, near - offset * 1000, &data),
    }
    .context("writing the clip")
}

/// Puts a clip together from several downloads, whole groups of pictures at a time. A download
/// starts at a key frame before the time asked for and can be stopped anywhere. So the newest
/// group is held back: if the next download has it again, that one counts.
struct Gops {
    from: i64,
    to: i64,
    held: Vec<Item>,
    bytes: usize,
    /// A download has begun, and nothing of it was used yet.
    begun: bool,
}

impl Gops {
    /// For `from..=to` (ms): from the last key frame at or before `from`.
    fn new(from: i64, to: i64) -> Self {
        Self {
            from,
            to,
            held: Vec::new(),
            bytes: 0,
            begun: true,
        }
    }

    /// The next packet; returns what can be written.
    fn push(&mut self, item: Item) -> Result<Vec<Item>> {
        let mut ready = Vec::new();
        match &item {
            Item::Video { pos, .. } if *pos > self.to => return Ok(ready),
            Item::Video { key: true, pos, .. } => {
                if std::mem::take(&mut self.begun)
                    && let Some(held) = self.held_from()
                {
                    if *pos < held {
                        // Written already.
                        self.begun = true;
                        return Ok(ready);
                    }
                    if *pos == held {
                        self.held.clear();
                    }
                }
                ready = std::mem::take(&mut self.held);
                self.bytes = 0;
                // The clip starts later than that.
                if *pos <= self.from {
                    ready.clear();
                }
            }
            // Nothing before the first key frame is usable.
            _ if self.begun || self.held.is_empty() => return Ok(ready),
            _ => {}
        }
        self.bytes += match &item {
            Item::Video { data, .. } | Item::Audio { data, .. } => data.len(),
        };
        if self.bytes > GOP_BYTES {
            bail!("the recorder sends no key frames");
        }
        self.held.push(item);
        Ok(ready)
    }

    /// The key frame of the group held back (ms): where the next download has to start.
    fn held_from(&self) -> Option<i64> {
        match self.held.first() {
            Some(Item::Video { pos, .. }) => Some(*pos),
            _ => None,
        }
    }

    /// No more comes: what is left.
    fn end(&mut self) -> Vec<Item> {
        std::mem::take(&mut self.held)
    }
}

/// A test clip as the clip of an event, over and over until that is full.
fn write_sample(
    want: &Want,
    cache: &Cache,
    es: &PathBuf,
    index: &PathBuf,
    codec: Codec,
) -> Result<()> {
    let data = std::fs::read(es).with_context(|| format!("reading {}", es.display()))?;
    let text =
        std::fs::read_to_string(index).with_context(|| format!("reading {}", index.display()))?;
    let mut frames = Vec::new();
    let mut off = 0;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let v: serde_json::Value = serde_json::from_str(line).context("bad index line")?;
        let key = match v["kind"].as_str() {
            Some("I") => true,
            Some("P") => false,
            _ => continue,
        };
        let len = v["bytes"].as_u64().context("index line without bytes")? as usize;
        let frame = data.get(off..off + len).context("index does not match")?;
        frames.push((key, frame));
        off += len;
    }
    if !frames.first().is_some_and(|f| f.0) {
        bail!("the test clip doesn't start with a key frame");
    }
    let zone = crate::clock::display_offset();
    let (from, to) = ((want.get.0 - zone) * 1000, (want.get.1 - zone) * 1000);
    let mut w = cache.writer(want.clip())?;
    // At the test clips' usual 15 frames a second.
    for (i, (key, frame)) in frames.iter().cycle().enumerate() {
        let ms = from + i as i64 * 1000 / 15;
        if ms > to {
            break;
        }
        w.video(codec, *key, ms, frame)?;
    }
    if w.finish()? == Outcome::Refused {
        bail!("there is no room for it");
    }
    Ok(())
}

/// Where the clips are kept; for test clips (`sample`) a folder of its own beside it.
pub fn folder(sample: bool) -> Option<PathBuf> {
    let dir = cache::cache_dir()?;
    Some(if sample {
        dir.with_file_name("event-clips-sample")
    } else {
        dir
    })
}

/// The mark on a row of the event list whose clip is here: a small disk drive.
pub fn mark(p: &egui::Painter, row: egui::Rect) {
    let c = egui::pos2(row.max.x - 16.0, row.center().y);
    let color = egui::Color32::from_gray(170);
    let case = egui::Rect::from_center_size(c, egui::vec2(14.0, 9.0));
    let line = egui::Stroke::new(1.2, color);
    p.rect_stroke(case, 2.0, line, egui::StrokeKind::Inside);
    p.circle_filled(case.right_center() - egui::vec2(3.5, 0.0), 1.2, color);
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use bc::bc::model::*;
    use bc::bc::xml::FileInfoRequest;
    use bc::bc_protocol::connection::mock::{
        MockConnection, MockConnectionBuilder, inspect_xml, reply_200_empty,
    };
    use bc::bcmedia::model::{BcMedia, BcMediaIframe, BcMediaPframe, VideoType};

    use super::*;
    use crate::cache::{Media, Record};
    use crate::clock::from_xml;

    /// 2027-01-10 12:00, device-local (and UTC, unless a test says otherwise).
    const NOON: i64 = 1_799_582_400;
    const KEY: &str = "192.0.2.1:9/0";

    /// A folder that is removed again.
    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let name = format!("nvrlink-event-clips-{}-{n}", std::process::id());
            Self(std::env::temp_dir().join(name))
        }
        fn files(&self) -> usize {
            std::fs::read_dir(&self.0).map_or(0, Iterator::count)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn shown(t: i64) -> i64 {
        t + crate::clock::display_offset()
    }

    /// The event at `start..=end` (UTC) of a recorder at UTC whose footage is `recordings`.
    fn want(o: &LiveOpts, (start, end): (i64, i64), recordings: &[(i64, i64)]) -> Option<Want> {
        let recordings: Vec<_> = recordings
            .iter()
            .map(|(a, b)| (shown(*a), shown(*b)))
            .collect();
        let id = (KEY.to_owned(), shown(start), shown(end));
        let source = Source::Recorder(o.clone());
        Want::new(id, &recordings, source, o.stream, shown(NOON + 86_400))
    }

    async fn recorder(script: MockConnectionBuilder) -> LiveOpts {
        let cam = BcCamera::from_mock_connection(script.build().await).await;
        let o = pipeline::signed_in_over(cam).await;
        o.guard.set_offset(0);
        o
    }

    fn shared(dir: &Scratch, open: bool) -> (Arc<Shared>, Cache) {
        let cache = Cache::open_at(Some(dir.0.clone()), 1 << 30).expect("opens");
        let shared = Shared {
            dir: None,
            store: Mutex::new(Store::Open(cache.clone())),
            wants: Mutex::default(),
            gate: watch::Sender::new(open),
            repaint: Arc::new(|| {}),
        };
        (Arc::new(shared), cache)
    }

    type Asked = Arc<Mutex<Vec<(i64, i64)>>>;

    /// The next download asked for is noted in `asked` and answered with two frames a second of
    /// `from..to` (UTC), with a key frame every 4 s of the clock.
    fn sends(
        script: MockConnectionBuilder,
        asked: &Asked,
        (from, to): (i64, i64),
    ) -> MockConnectionBuilder {
        let asked = asked.clone();
        let reply = move |req: &Bc| {
            let list = inspect_xml(req).file_info_request.as_ref();
            let Some(FileInfoRequest::Download {
                start_time,
                end_time,
                ..
            }) = list.map(|l| &l.item)
            else {
                panic!("not a download");
            };
            lock(&asked).push((from_xml(start_time), from_xml(end_time)));
            let packet = |m: BcMedia| Bc {
                meta: reply_200_empty(req).meta,
                body: BcBody::ModernMsg(ModernMsg {
                    extension: None,
                    payload: Some(BcPayloads::Binary(m.serialize(vec![]).unwrap())),
                }),
            };
            let mut all = vec![reply_200_empty(req)];
            for half in from * 2..to * 2 {
                let us = ((half - NOON * 2) * 500_000) as u32;
                let data = half.to_le_bytes().to_vec();
                all.push(packet(if half % 8 == 0 {
                    BcMedia::Iframe(BcMediaIframe {
                        video_type: VideoType::H264,
                        microseconds: us,
                        time: Some((half / 2) as u32),
                        data,
                    })
                } else {
                    BcMedia::Pframe(BcMediaPframe {
                        video_type: VideoType::H264,
                        microseconds: us,
                        data,
                    })
                }));
            }
            all
        };
        script
            .expect_msg(MSG_ID_REPLAY_DOWNLOAD)
            .reply_with_many(reply)
    }

    /// What is in the clip of `w`: each frame's half second, as it was sent.
    fn kept(w: &Want, cache: &Cache) -> Vec<i64> {
        let (a, b) = w.need_unix();
        let mut clip = cache.open_clip(&w.clip(), a, b).expect("kept");
        std::iter::from_fn(|| clip.next().unwrap())
            .map(|r: Record| {
                let half = i64::from_le_bytes(r.data.try_into().unwrap());
                assert_eq!(r.unix_ms, half * 500, "its time");
                let key = matches!(r.media, Media::Video { key: true, .. });
                assert_eq!(key, half % 8 == 0);
                half
            })
            .collect()
    }

    #[test]
    fn an_events_clip_has_some_seconds_around_it_but_only_its_own_footage() {
        let o = pipeline::no_recorder();
        let day = (NOON - 3_600, NOON + 3_600);
        let w = want(&o, (NOON, NOON + 20), &[day]).unwrap();
        assert_eq!(w.get, (shown(NOON - 5), shown(NOON + 25)));
        assert!(w.need.0 >= w.get.0 && w.need.1 <= w.get.1);
        assert!(w.need.0 <= shown(NOON) && shown(NOON + 20) <= w.need.1);
        // Recorded for this event alone; another one just before.
        let recs = [(NOON - 40, NOON - 8), (NOON - 1, NOON + 21)];
        let w = want(&o, (NOON, NOON + 20), &recs).unwrap();
        assert_eq!(w.get, (shown(NOON - 1), shown(NOON + 21)));
        assert_eq!(w.recordings.len(), 1);
        // Recordings that follow on are one stretch.
        let recs = [(NOON - 40, NOON - 2), (NOON - 1, NOON + 21)];
        let w = want(&o, (NOON, NOON + 20), &recs).unwrap();
        assert_eq!(w.get.0, shown(NOON - 5));
        assert_eq!(w.recordings.len(), 2);
        // A long one: its first two minutes.
        let w = want(&o, (NOON, NOON + 1_800), &[day]).unwrap();
        assert_eq!(w.get.1, shown(NOON + 125));
        // No footage.
        assert!(want(&o, (NOON, NOON + 20), &[(NOON + 60, NOON + 90)]).is_none());
        assert!(want(&o, (NOON, NOON + 20), &[]).is_none());
        // Not over for long enough.
        let id = (KEY.to_owned(), shown(NOON), shown(NOON + 20));
        let recs = [(shown(day.0), shown(day.1))];
        let at = |now| {
            Want::new(
                id.clone(),
                &recs,
                Source::Recorder(o.clone()),
                o.stream,
                now,
            )
        };
        assert!(at(shown(NOON + 84)).is_none());
        assert!(at(shown(NOON + 85)).is_some());
    }

    #[test]
    fn a_download_runs_only_when_nothing_else_needs_the_recorder() {
        let idle = Busy::default();
        assert!(idle.leaves_room());
        assert!(Busy { playing: 1, ..idle }.leaves_room());
        for busy in [
            Busy { playing: 2, ..idle },
            Busy {
                playing: 1,
                fast: true,
                ..idle
            },
            Busy { away: true, ..idle },
            Busy {
                starting: true,
                ..idle
            },
            Busy {
                saving: true,
                ..idle
            },
        ] {
            assert!(!busy.leaves_room(), "{busy:?}");
        }
    }

    #[tokio::test]
    async fn a_clip_comes_in_short_requests_without_a_hole_or_a_frame_twice() {
        let asked = Asked::default();
        // 50 s are wanted. Each download starts at the key frame before the time asked for.
        let script = sends(MockConnection::new(), &asked, (NOON - 8, NOON + 25));
        let script = sends(script, &asked, (NOON + 20, NOON + 46));
        let o = recorder(script).await;
        let w = want(&o, (NOON, NOON + 40), &[(NOON - 900, NOON + 900)]).unwrap();
        let dir = Scratch::new();
        let (shared, cache) = shared(&dir, true);
        *lock(&shared.wants) = vec![w.clone()];
        let mut p = Progress::default();
        step(&shared, &mut p).await;
        assert!(p.job.is_some(), "more to come");
        assert!(w.size_in(&cache).is_none(), "not offered yet");
        // (The turns are free in between.)
        assert!(o.guard.try_download_turns().is_some());
        step(&shared, &mut p).await;
        assert!(p.job.is_none() && p.failed.is_empty());
        assert_eq!(
            *lock(&asked),
            [(NOON - 5, NOON + 25), (NOON + 24, NOON + 46)]
        );
        let all: Vec<i64> = ((NOON - 8) * 2..(NOON + 46) * 2).collect();
        assert_eq!(kept(&w, &cache), all);
        // Nothing is asked for again. (The script has no more.)
        step(&shared, &mut p).await;
        assert!(p.job.is_none() && p.failed.is_empty());
    }

    #[tokio::test]
    async fn a_download_steps_aside_at_once_and_goes_on_where_it_was() {
        let asked = Asked::default();
        let stopped = Arc::new(AtomicU32::new(0));
        let script = sends(MockConnection::new(), &asked, (NOON - 8, NOON + 10));
        let script = {
            let stopped = stopped.clone();
            script
                .expect_msg(MSG_ID_REPLAY_DOWNLOAD_STOP)
                .reply_with(move |req| {
                    stopped.fetch_add(1, Ordering::SeqCst);
                    reply_200_empty(req)
                })
        };
        let script = sends(script, &asked, (NOON + 8, NOON + 26));
        let o = recorder(script).await;
        let w = want(&o, (NOON, NOON + 20), &[(NOON - 900, NOON + 900)]).unwrap();
        let dir = Scratch::new();
        let (shared, cache) = shared(&dir, true);
        *lock(&shared.wants) = vec![w.clone()];
        let mut p = Progress::default();
        let shut = async {
            // Once the frames sent have come, and before it is quiet for long.
            tokio::time::sleep(Duration::from_millis(500)).await;
            shared.gate.send_replace(false);
            let t = Instant::now();
            while stopped.load(Ordering::SeqCst) == 0 {
                assert!(t.elapsed() < Duration::from_secs(1), "not stopped");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::join!(step(&shared, &mut p), shut);
        assert!(p.job.is_some() && p.failed.is_empty());
        assert!(o.guard.try_download_turns().is_some(), "both are free");
        // Shut: nothing is sent.
        step(&shared, &mut p).await;
        assert_eq!(lock(&asked).len(), 1);
        shared.gate.send_replace(true);
        step(&shared, &mut p).await;
        assert_eq!(
            *lock(&asked),
            [(NOON - 5, NOON + 26), (NOON + 8, NOON + 26)]
        );
        let all: Vec<i64> = ((NOON - 8) * 2..(NOON + 26) * 2).collect();
        assert_eq!(kept(&w, &cache), all);
    }

    #[tokio::test]
    async fn turning_it_off_leaves_no_unfinished_file() {
        let asked = Asked::default();
        // (It stops sending half way.)
        let o = recorder(sends(MockConnection::new(), &asked, (NOON - 8, NOON + 10))).await;
        let w = want(&o, (NOON, NOON + 20), &[(NOON - 900, NOON + 900)]).unwrap();
        let dir = Scratch::new();
        let rt = tokio::runtime::Handle::current();
        let mut c = EventClips::new(&rt, Arc::new(|| {}), Some(dir.0.clone()));
        let files = async |n: usize| {
            let t = Instant::now();
            while !(dir.0.exists() && dir.files() == n) {
                assert!(t.elapsed() < Duration::from_secs(8), "not {n} files");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        c.configure(true, 5);
        c.plan(vec![w]);
        c.allow(Busy::default());
        files(1).await;
        c.configure(false, 5);
        files(0).await;
        assert_eq!(c.usage().clips, 0);
    }

    #[tokio::test]
    async fn a_download_never_waits_in_line_for_the_recorder() {
        // (No script: a request would fail.)
        let o = recorder(MockConnection::new()).await;
        let w = want(&o, (NOON, NOON + 20), &[(NOON - 900, NOON + 900)]).unwrap();
        let dir = Scratch::new();
        let (shared, _cache) = shared(&dir, true);
        *lock(&shared.wants) = vec![w];
        let mut p = Progress::default();
        let setting_up = o.guard.replay_turn().await;
        step(&shared, &mut p).await;
        drop(setting_up);
        let saving = o.guard.download_turn().await;
        step(&shared, &mut p).await;
        drop(saving);
        assert!(p.job.is_some() && p.failed.is_empty(), "later");
    }

    /// A session's own stream is SD, whatever the clips are kept in.
    #[tokio::test]
    async fn a_clip_is_downloaded_in_the_stream_it_is_looked_for_in() {
        let asked = Asked::default();
        let mut o = recorder(sends(MockConnection::new(), &asked, (NOON - 8, NOON + 26))).await;
        o.stream = StreamKind::Sub;
        let id = (KEY.to_owned(), shown(NOON), shown(NOON + 20));
        let recordings = [(shown(NOON - 900), shown(NOON + 900))];
        let source = Source::Recorder(o);
        let now = shown(NOON + 86_400);
        let w = Want::new(id, &recordings, source, StreamKind::Main, now).unwrap();
        let dir = Scratch::new();
        let (shared, cache) = shared(&dir, true);
        *lock(&shared.wants) = vec![w.clone()];
        let mut p = Progress::default();
        step(&shared, &mut p).await;
        assert!(p.failed.is_empty());
        assert!(w.size_in(&cache).is_some());
    }

    #[tokio::test]
    async fn another_utc_offset_is_another_clip() {
        let asked = Asked::default();
        let script = sends(MockConnection::new(), &asked, (NOON - 8, NOON + 26));
        let script = sends(script, &asked, (NOON - 8, NOON + 10));
        let o = recorder(script).await;
        let w = want(&o, (NOON, NOON + 20), &[(NOON - 900, NOON + 900)]).unwrap();
        let dir = Scratch::new();
        let (shared, cache) = shared(&dir, true);
        *lock(&shared.wants) = vec![w.clone()];
        let mut p = Progress::default();
        step(&shared, &mut p).await;
        assert!(w.size_in(&cache).is_some());
        o.guard.set_offset(3_600);
        assert!(
            w.size_in(&cache).is_none(),
            "its list means other times now"
        );
        o.guard.set_offset(0);
        assert!(w.size_in(&cache).is_some());

        // It changes while one is downloaded: that isn't kept.
        cache.remove_cameras(|_| true);
        let change = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            o.guard.set_offset(3_600);
        };
        tokio::join!(step(&shared, &mut p), change);
        assert_eq!(p.failed.len(), 1);
        assert_eq!((cache.usage(), dir.files()), ((0, 0), 0));
    }

    #[tokio::test]
    async fn events_that_fill_the_cap_are_not_downloaded_over_and_over() {
        let o = pipeline::no_recorder();
        let day = [(NOON - 3_600, NOON + 3_600)];
        let wants: Vec<_> = (0..3)
            .map(|n| want(&o, (NOON + n * 100, NOON + n * 100 + 20), &day).unwrap())
            .collect();
        let dir = Scratch::new();
        let (_, cache) = shared(&dir, true);
        let mut p = Progress::default();
        let next = |p: &Progress| choose(&wants, &cache, p).map(|w| w.id.1);
        assert_eq!(next(&p), Some(wants[0].id.1), "the most wanted first");
        fail(&mut p, wants[0].id.clone(), "test");
        assert_eq!(next(&p), Some(wants[1].id.1), "that one later again");
        // Room for one of 30 s, as far as it is known, and then for none.
        cache.set_cap(30 * GUESS);
        assert!(next(&p).is_some());
        cache.set_cap(30 * GUESS - 1);
        assert!(next(&p).is_none());
        // Clips turn out to be smaller.
        p.seen = (30 * GUESS / 2, 30);
        assert!(next(&p).is_some());
    }

    #[tokio::test]
    async fn the_folder_is_made_when_it_is_turned_on_and_emptied_when_asked() {
        let dir = Scratch::new();
        let rt = tokio::runtime::Handle::current();
        let mut c = EventClips::new(&rt, Arc::new(|| {}), Some(dir.0.clone()));
        let eventually = async |f: &dyn Fn() -> bool| {
            let t = Instant::now();
            while !f() && t.elapsed() < Duration::from_secs(5) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            f()
        };
        c.configure(false, 5);
        c.allow(Busy::default());
        assert!(!*c.shared.gate.borrow(), "off");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!dir.0.exists(), "off leaves nothing behind");
        c.configure(true, 5);
        assert!(eventually(&|| c.shared.cache().is_some()).await);
        let cache = c.shared.cache().unwrap();
        assert_eq!(cache.cap(), 5_000_000_000);
        let keep = |camera: &str| {
            let mut w = cache.writer(clip_key(camera, StreamKind::Main, 0)).unwrap();
            w.video(Codec::H264, true, NOON * 1000, &[1; 10]).unwrap();
            w.finish().unwrap();
        };
        for camera in [KEY, "192.0.2.1:90/0", "192.0.2.2:9/0"] {
            keep(camera);
        }
        assert_eq!(c.usage().clips, 3);
        // A removed device.
        c.forget_device("192.0.2.1:9/");
        assert!(eventually(&|| c.usage().clips == 2).await);
        // Removed earlier.
        c.only_devices(vec!["192.0.2.2:9/".into()]);
        assert!(eventually(&|| c.usage().clips == 1).await);
        // Gone from the list of devices, in whatever way.
        keep(KEY);
        c.follow_devices(vec!["192.0.2.1:9/".into(), "192.0.2.2:9/".into()]);
        c.follow_devices(vec!["192.0.2.3:9/".into(), "192.0.2.2:9/".into()]);
        assert!(eventually(&|| c.usage().clips == 1).await);
        // Off keeps what is there, until it is cleared.
        c.configure(false, 5);
        assert_eq!(c.usage().clips, 1);
        c.clear();
        assert!(eventually(&|| c.usage().clips == 0 && dir.files() == 0).await);
    }

    #[tokio::test]
    async fn a_picked_event_plays_from_disk_only_in_a_stream_that_will_do() {
        let dir = Scratch::new();
        let rt = tokio::runtime::Handle::current();
        let mut c = EventClips::new(&rt, Arc::new(|| {}), None);
        let (_, cache) = shared(&dir, true);
        *lock(&c.shared.store) = Store::Open(cache.clone());
        let mut o = pipeline::no_recorder();
        for (stream, both) in [(StreamKind::Main, true), (StreamKind::Sub, false)] {
            o.stream = stream;
            let w = want(&o, (NOON, NOON + 20), &[(NOON - 900, NOON + 900)]).unwrap();
            c.on = true;
            assert!(c.plan(vec![w.clone()]).is_empty());
            assert!(c.pick(&w.id, stream, 1).is_none(), "not here");
            let mut f = cache.writer(w.clip()).unwrap();
            for s in 0..=30 {
                let ms = (NOON - 5 + s) * 1000;
                f.video(Codec::H264, true, ms, &[1]).unwrap();
            }
            f.finish().unwrap();
            assert!(c.plan(vec![w.clone()]).contains(&w.id));
            let other = match stream {
                StreamKind::Main => StreamKind::Sub,
                _ => StreamKind::Main,
            };
            assert!(c.pick(&w.id, stream, 8).is_some());
            assert_eq!(c.pick(&w.id, other, 1).is_some(), both);
            assert!(c.pick(&w.id, other, 2).is_none(), "SD keeps up, HD doesn't");
            let pick = c.pick(&w.id, stream, 1).unwrap();
            assert!(pick.open(shown(NOON - 2)).await.is_some());
            assert!(pick.open(shown(NOON + 24)).await.is_some());
            assert!(pick.open(shown(NOON + 25)).await.is_none(), "past its end");
            assert!(pick.open(shown(NOON - 60)).await.is_none());
            c.on = false;
            assert!(c.pick(&w.id, stream, 1).is_none(), "turned off");
        }
    }
}
