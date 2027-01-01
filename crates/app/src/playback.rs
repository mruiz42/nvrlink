//! Playback of recordings: state, background queries to the NVR, and the calendar,
//! transport controls and timeline widgets.
//!
//! Every camera on screen plays from the same playhead. Seeking, changing speed or
//! resuming bumps `generation`, which gives every tile a fresh pipeline starting at the
//! playhead (see `App::sync_pipelines`).

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bc::bc_protocol::Recording;
use eframe::egui::{
    self, Align2, Color32, CursorIcon, FontId, Rect, Sense, Stroke, StrokeKind, pos2, vec2,
};

use crate::clock::{self, Day, from_xml, hms, to_xml};
use crate::layout::ChannelKey;
use crate::pipeline::{self, LiveOpts, Repaint};

mod moments;

/// Tile ids for playback pipelines are the channel id plus this, so their GPU textures
/// never collide with live ones.
pub const ID_BASE: u64 = 1 << 32;

pub const SPEEDS: &[u32] = &[1, 2, 4, 8];

/// Event kinds shown on the timeline (and filter toggles).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Kind {
    Motion,
    Animal,
    Vehicle,
    Person,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Motion, Kind::Person, Kind::Vehicle, Kind::Animal];

    /// Most important first: what an event with several is coloured and named by.
    const RANKED: [Kind; 4] = [Kind::Person, Kind::Vehicle, Kind::Animal, Kind::Motion];

    /// From a device alarm / AI type string (`people`, `vehicle`, `dog_cat`, `MD`, …).
    pub fn of(alarm_type: &str) -> Self {
        match alarm_type {
            "people" | "face" => Kind::Person,
            "vehicle" | "nonmotorveh" => Kind::Vehicle,
            "dog_cat" => Kind::Animal,
            _ => Kind::Motion,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Kind::Motion => "Motion",
            Kind::Person => "Person",
            Kind::Vehicle => "Vehicle",
            Kind::Animal => "Animal",
        }
    }
    pub fn color(self) -> Color32 {
        match self {
            Kind::Person => Color32::from_rgb(235, 85, 75),
            Kind::Vehicle => Color32::from_rgb(185, 115, 235),
            Kind::Animal => Color32::from_rgb(245, 160, 60),
            Kind::Motion => Color32::from_rgb(235, 205, 70),
        }
    }
    pub fn index(self) -> usize {
        self as usize
    }
}

/// A motion / AI event: local start and end seconds.
#[derive(Clone, Debug)]
pub struct Event {
    pub start: i64,
    pub end: i64,
    pub kind: Kind,
}

/// Recordings shown on the timeline, per camera, for the selected day.
#[derive(Default)]
struct Shared {
    /// Device UTC offset in seconds, once known.
    offset: Option<i64>,
    /// Month (first day) → days with footage (union over cameras).
    month_days: HashMap<Day, BTreeSet<u8>>,
    /// Day → camera → recordings.
    recordings: HashMap<Day, HashMap<ChannelKey, Vec<Recording>>>,
    /// Day → camera → motion / AI events.
    events: HashMap<Day, HashMap<ChannelKey, Vec<Event>>>,
    loading: BTreeSet<String>,
    /// Days whose search found nothing on any camera.
    empty_days: BTreeSet<Day>,
    error: Option<String>,
    /// Lookups that failed for some camera (by loading tag): fetched again after this.
    retry_at: HashMap<String, Instant>,
}

impl Shared {
    /// Whether the cached result of `tag` is incomplete and due to be fetched again.
    fn due(&self, tag: &str) -> bool {
        self.retry_at.get(tag).is_some_and(|t| Instant::now() >= *t)
    }

    /// A lookup ended: done loading; when some camera failed, show why and fetch it
    /// again later, else clear an earlier failure.
    fn finished(&mut self, tag: &str, failed: Option<anyhow::Error>) {
        self.loading.remove(tag);
        match failed {
            Some(e) => {
                self.error = Some(format!("{e:#}"));
                self.retry_at
                    .insert(tag.to_owned(), Instant::now() + LOOKUP_RETRY);
            }
            None => {
                if self.retry_at.remove(tag).is_some() {
                    self.error = None;
                }
            }
        }
    }
}

/// How long a lookup that failed for some camera waits before it is fetched again.
const LOOKUP_RETRY: Duration = Duration::from_secs(10);

/// `f` on a view of the session's connection for `opts`' camera, tried a few times: the
/// recorder can be briefly busy or out of connections. A rejected password isn't retried.
async fn retrying<T, F, Fut>(opts: &LiveOpts, mut f: F) -> anyhow::Result<T>
where
    F: FnMut(bc::bc_protocol::BcCamera) -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    let mut wait = Duration::from_millis(500);
    let mut attempt = 1;
    loop {
        let r = match pipeline::connect(opts).await {
            Ok(cam) => f(cam).await,
            Err(e) => Err(e),
        };
        match r {
            Ok(v) => return Ok(v),
            Err(e) if pipeline::is_fatal(&e) || attempt == 3 => return Err(e),
            Err(e) => log::debug!("playback lookup: {e:#}; trying again"),
        }
        tokio::time::sleep(wait).await;
        wait *= 2;
        attempt += 1;
    }
}

/// Where playback opens by default, given `now` and each camera's newest recording end
/// today (device-local seconds).
///
/// Five minutes ago, unless a camera's recordings don't reach that far yet (the recorder
/// lists footage some time after writing it): then just before the earliest of those
/// ends, so every recording camera opens on footage. Cameras whose newest recording
/// ended over an hour before the newest of all (motion-only recording, offline) are left
/// out, so they don't pull playback hours into the past; they skip ahead to their next
/// recording as before.
pub fn safe_start(now: i64, latest_ends: &[i64]) -> i64 {
    const MARGIN: i64 = 30;
    let default = now - 300;
    let Some(&newest) = latest_ends.iter().max() else {
        return default;
    };
    latest_ends
        .iter()
        .copied()
        .filter(|&e| e >= newest - 3600)
        .min()
        .map_or(default, |e| default.min(e - MARGIN))
}

pub struct Playback {
    shared: Arc<Mutex<Shared>>,
    /// Selected day (None until the device's clock is known).
    pub day: Option<Day>,
    /// Month shown in the calendar.
    month: Option<Day>,
    /// Where playback (re)started, in device-local seconds.
    pub playhead: i64,
    /// When the pipelines were (re)started, to extrapolate the playhead.
    started: Instant,
    pub speed: u32,
    pub paused: bool,
    /// Bumped on every seek / speed change / resume: pipelines are keyed by it.
    pub generation: u64,
    /// The presentation clock of this generation's tiles (new with each generation).
    pub clock: Arc<pipeline::PlayClock>,
    /// Visible part of the day on the timeline: (start offset in s, length in s).
    view: (f32, f32),
    /// Position reported by the tiles this frame (kept while paused).
    last_pos: Option<i64>,
    /// The latest reported position and when, to estimate from when no tile reports.
    last_seen: Option<(i64, Instant)>,
    /// A seek is loading (since when): further clicks are queued, not started.
    seeking: Option<Instant>,
    /// The newest click made while a seek was loading.
    pending_seek: Option<i64>,
    /// A day was picked: jump to its first recording once its list has loaded.
    pending_day: Option<Day>,
    /// Shown under the controls (e.g. "No recordings on …").
    pub notice: Option<String>,
    /// Which event kinds are shown (indexed by `Kind as usize`).
    show: [bool; 4],
    /// The event picked in the list or on the timeline. Playback
    /// running on into the next one takes the selection along.
    selected: Option<Item>,
    /// Scroll the event list to the selection on the next frame.
    scroll_to_selected: bool,
    /// Scroll the event list to the event nearest this time on the next frame (set by a
    /// seek, so the list keeps up with a time picked on the timeline).
    scroll_near: Option<i64>,
    /// The event list as last drawn: its scroll offset and height.
    list_view: (f32, f32),
    /// Where to start once the device clock is known (instead of five minutes ago).
    start_at: Option<i64>,
    /// The camera the last pick was on: the playhead follows it while it is on screen.
    pub follow: Option<ChannelKey>,
    /// The camera to show alone: its event was double-clicked (taken each frame).
    pub focus_request: Option<ChannelKey>,
    /// A camera whose event was just picked: the app selects it (taken each frame).
    pub select_request: Option<ChannelKey>,
    /// Zoom the timeline to the day's footage once that is listed.
    fit: bool,
    /// Clip marks (display seconds): in, out.
    marks: [Option<i64>; 2],
    /// "Save clip" was asked for: the camera (None: the selected one) and the range
    /// (taken by the app each frame).
    pub clip_request: Option<(Option<ChannelKey>, i64, i64)>,
    /// Opening without a time: waiting (since when) for today's recordings to choose a
    /// start every camera has footage for. No pipelines run meanwhile.
    choosing_start: Option<Instant>,
    /// The Moment being played, if one is.
    reel: Option<moments::Reel>,
    /// The Moments whose events are shown in the list (camera and start of one of them).
    opened: Vec<(ChannelKey, i64)>,
    /// The events whose clip is on this computer (see `event_clips`), set by the app.
    pub on_disk: std::collections::HashSet<crate::event_clips::EventId>,
}

/// One row of the event list and one mark on the timeline: on a camera that records only
/// events, a clip with everything seen in it; else an event (overlapping events of the
/// same kind on the same camera merged).
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub key: ChannelKey,
    pub camera: String,
    pub start: i64,
    pub end: i64,
    /// Most important first; empty when the recorder doesn't say why it recorded a clip.
    pub kinds: Vec<Kind>,
}

impl Item {
    /// What was seen: "Person, Vehicle". Motion goes without saying next to another kind.
    fn label(&self) -> String {
        let named = match self.kinds.as_slice() {
            [] => return "Recording".into(),
            [first, rest @ ..] => std::iter::once(first)
                .chain(rest.iter().filter(|k| **k != Kind::Motion))
                .map(|k| k.label()),
        };
        named.collect::<Vec<_>>().join(", ")
    }

    fn color(&self) -> Color32 {
        self.kinds
            .first()
            .map_or(Color32::from_rgb(120, 170, 220), |k| k.color())
    }

    /// How much it matters when marks overlap: higher is drawn on top.
    fn rank(&self) -> usize {
        let first = self.kinds.first();
        let place = Kind::RANKED.iter().position(|k| Some(k) == first);
        place.map_or(0, |i| Kind::RANKED.len() - i)
    }
}

/// The item nearest `t`: one that covers it, else the one whose start or end is closest
/// (the later one on a tie). None for an empty list.
fn nearest(items: &[Item], t: i64) -> Option<usize> {
    // Items are newest first, so on a tie `min_by_key` keeps the later one.
    items
        .iter()
        .enumerate()
        .min_by_key(|(_, i)| {
            let end = i.end.max(i.start);
            if t < i.start {
                i.start - t
            } else if t > end {
                t - end
            } else {
                0
            }
        })
        .map(|(n, _)| n)
}

/// A camera's `recordings` as stretches of footage (start, end), in order: recordings that
/// follow on within a few seconds are one stretch.
fn stretches(recordings: &[Recording]) -> Vec<(i64, i64)> {
    const JOIN: i64 = 5;
    let mut all: Vec<(i64, i64)> = recordings
        .iter()
        .map(|r| (from_xml(&r.start), from_xml(&r.end)))
        .collect();
    all.sort_unstable();
    let mut out: Vec<(i64, i64)> = Vec::new();
    for (a, b) in all {
        match out.last_mut() {
            Some(last) if a <= last.1 + JOIN => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// Footage that was recorded because something happened.
struct Clip {
    start: i64,
    end: i64,
    /// Why, as far as the recorder says.
    kinds: BTreeSet<Kind>,
}

/// The clips among a camera's `recordings`: footage that isn't on a schedule, and short
/// enough to be one thing that happened. (A recorder can also mark parts of continuous
/// footage as motion: those join the scheduled parts around them, and aren't clips.)
fn clips(recordings: &[Recording]) -> Vec<Clip> {
    const LONGEST: i64 = 1_800;
    stretches(recordings)
        .into_iter()
        .filter(|(a, b)| b - a <= LONGEST)
        .filter_map(|(start, end)| {
            let mut kinds = BTreeSet::new();
            for r in recordings {
                if !(start..=end).contains(&from_xml(&r.start)) {
                    continue;
                }
                for t in &r.record_types {
                    match t.as_str() {
                        "sched" | "manual" => return None,
                        "" | "other" | "legacy" | "loss" => {}
                        t => {
                            kinds.insert(Kind::of(t));
                        }
                    }
                }
            }
            Some(Clip { start, end, kinds })
        })
        .collect()
}

/// What a pick of a time on the timeline plays.
#[derive(Clone, Debug, PartialEq)]
struct Aim {
    /// Where to start.
    at: i64,
    /// The camera and footage picked, when the time itself has none.
    instead: Option<(ChannelKey, (i64, i64))>,
}

/// Where to play from for a pick at `t`: there, if one of the cameras has footage then,
/// else the nearest footage before or after. `footage` holds each camera's [`stretches`].
///
/// The device itself only ever goes on to the next recording, so on a camera that records
/// events only, a pick just past a clip played the next one, however far off.
fn aim(footage: &[(ChannelKey, Vec<(i64, i64)>)], t: i64) -> Aim {
    /// Footage before the pick that is longer than this plays its last moments, not all of
    /// it from the start.
    const CLIP: i64 = 300;
    const TAIL: i64 = 30;
    let all = || {
        footage
            .iter()
            .flat_map(|(k, v)| v.iter().map(move |s| (k, *s)))
    };
    let here = Aim {
        at: t,
        instead: None,
    };
    if all().any(|(_, (a, b))| (a..b).contains(&t)) {
        return here;
    }
    // On a tie, the later one.
    let nearest = all().min_by_key(|&(_, (a, b))| if t < a { (a - t, 0) } else { (t - b, 1) });
    let Some((key, (a, b))) = nearest else {
        return here;
    };
    let at = if b <= t && b - a > CLIP { b - TAIL } else { a };
    Aim {
        at,
        instead: Some((key.clone(), (a, b))),
    }
}

/// Whether a click at `x` on an event's mark means the event from its start, rather than
/// the time at `x`: on a mark too narrow to aim within, and at the start of a wide one.
/// Without the second kind, no time inside an event could be picked, and on a camera that
/// records only events that is all its footage.
fn means_start(mark: Rect, x: f32) -> bool {
    const WIDE: f32 = 24.0;
    const START: f32 = 8.0;
    mark.width() < WIDE || x < mark.min.x + START
}

/// Where an event's mark goes, from its start and end on screen: a short one is widened to
/// be seen and hit, as far as the `next` one on its row leaves room.
fn mark_span(x0: f32, x1: f32, next: Option<f32>) -> (f32, f32) {
    const SEEN: f32 = 2.0;
    const EASY: f32 = 7.0;
    let room = next.map_or(f32::MAX, |n| n - 1.0);
    (x0, x1.max((x0 + EASY).min(room)).max(x0 + SEEN))
}

/// The mark at `pt` among `marks` (in drawing order): the one nearest sideways, within a
/// few pixels of slack as marks can be very thin; of equally near ones, the one on top.
fn mark_at(marks: impl IntoIterator<Item = Rect>, pt: egui::Pos2) -> Option<usize> {
    const SLACK: f32 = 3.0;
    let mut best: Option<(f32, usize)> = None;
    for (i, r) in marks.into_iter().enumerate() {
        let off = (r.min.x - pt.x).max(pt.x - r.max.x).max(0.0);
        if off <= SLACK && r.y_range().contains(pt.y) && best.is_none_or(|(d, _)| off <= d) {
            best = Some((off, i));
        }
    }
    best.map(|(_, i)| i)
}

/// What is listed of each camera: its events and its recordings.
type Found<'a> = (
    &'a HashMap<ChannelKey, Vec<Event>>,
    &'a HashMap<ChannelKey, Vec<Recording>>,
);

/// What happened on the given cameras (key, name), newest first, as far as its kind is
/// shown: see [`Item`]. Events of the same kind on the same camera that overlap or are at
/// most `MERGE_GAP` seconds apart become one item.
fn list_items(rows: &[(ChannelKey, String)], found: Found, show: &[bool; 4]) -> Vec<Item> {
    const MERGE_GAP: i64 = 2;
    /// An event's times and its clip's can differ by this much.
    const SLACK: i64 = 5;
    let (events, recordings) = found;
    let mut out = Vec::new();
    for (key, camera) in rows {
        let item = |start: i64, end: i64, kinds: Vec<Kind>| Item {
            key: key.clone(),
            camera: camera.clone(),
            start,
            end: end.max(start),
            kinds,
        };
        let mut clips = clips(recordings.get(key).map_or(&[], Vec::as_slice));
        // The events that aren't in a clip.
        let mut rest: Vec<&Event> = Vec::new();
        for e in events.get(key).into_iter().flatten() {
            let shared = |c: &Clip| e.end.min(c.end) - e.start.max(c.start);
            match clips.iter_mut().max_by_key(|c| shared(c)) {
                Some(c) if shared(c) >= -SLACK => {
                    c.kinds.insert(e.kind);
                }
                _ => rest.push(e),
            }
        }
        for c in clips {
            let kinds: Vec<Kind> = Kind::RANKED
                .into_iter()
                .filter(|k| c.kinds.contains(k))
                .collect();
            // One recorded for no known reason goes with motion.
            let shown = kinds.iter().any(|k| show[k.index()])
                || (kinds.is_empty() && show[Kind::Motion.index()]);
            if shown {
                out.push(item(c.start, c.end, kinds));
            }
        }
        for kind in Kind::ALL {
            if !show[kind.index()] {
                continue;
            }
            let mut these: Vec<&Event> = rest.iter().copied().filter(|e| e.kind == kind).collect();
            these.sort_by_key(|e| e.start);
            let mut cur: Option<Item> = None;
            for e in these {
                match &mut cur {
                    Some(c) if e.start <= c.end + MERGE_GAP => c.end = c.end.max(e.end),
                    _ => {
                        out.extend(cur.take());
                        cur = Some(item(e.start, e.end, vec![kind]));
                    }
                }
            }
            out.extend(cur);
        }
    }
    out.sort_by(|a, b| b.start.cmp(&a.start).then_with(|| a.camera.cmp(&b.camera)));
    out
}

/// [`list_items`] over several days (merged per camera, so what happened across midnight
/// is one row), keeping those that end at or after `since`.
fn recent_items(
    rows: &[(ChannelKey, String)],
    days: &[Found],
    show: &[bool; 4],
    since: Option<i64>,
) -> Vec<Item> {
    fn merged<T: Clone>(
        days: impl Iterator<Item = impl IntoIterator<Item = (ChannelKey, Vec<T>)>>,
    ) -> HashMap<ChannelKey, Vec<T>> {
        let mut all: HashMap<ChannelKey, Vec<T>> = HashMap::new();
        for (k, v) in days.flatten() {
            all.entry(k).or_default().extend(v);
        }
        all
    }
    let events = merged(days.iter().map(|d| d.0.clone()));
    let recordings = merged(days.iter().map(|d| d.1.clone()));
    let mut items = list_items(rows, (&events, &recordings), show);
    if let Some(t) = since {
        items.retain(|i| i.end >= t);
    }
    items
}

/// A device's recordings (its own local times) as display times, keeping those that
/// touch display day `day`.
fn to_display_recordings(recs: Vec<Recording>, shift: i64, day: Day) -> Vec<Recording> {
    let (a, b) = (day.start(), day.start() + 86_399);
    let mut out: Vec<Recording> = recs
        .into_iter()
        .map(|mut r| {
            if shift != 0 {
                r.start = to_xml(from_xml(&r.start) - shift);
                r.end = to_xml(from_xml(&r.end) - shift);
            }
            r
        })
        .filter(|r| from_xml(&r.end) >= a && from_xml(&r.start) <= b)
        .collect();
    out.sort_by_key(|r| from_xml(&r.start));
    out.dedup_by(|x, y| x.name == y.name && from_xml(&x.start) == from_xml(&y.start));
    out
}

/// The device months (their 1st days) whose days can touch display month `month`, for a
/// device `shift` seconds ahead of the display (device time = display time + shift).
fn device_months(month: Day, shift: i64) -> Vec<Day> {
    let last = month.add_months(1).start() - 1 + shift;
    let mut m = Day::from_local(month.start() + shift).first_of_month();
    let mut out = Vec::new();
    while m.start() <= last {
        out.push(m);
        m = m.add_months(1);
    }
    out
}

/// The days of display month `month` touched by the recorded `days` (day numbers) of device
/// month `dev_month`.
///
/// A device day in another zone overlaps two display days, and the device only says the day
/// has footage, not when. Both get a dot: a dot on a day that turns out empty costs a
/// notice when opened, while a missing dot hides footage.
fn to_display_days(month: Day, dev_month: Day, days: &[u32], shift: i64) -> BTreeSet<u8> {
    let (first, last) = (month.start(), month.add_months(1).start() - 1);
    let valid = 1..=u32::from(clock::days_in_month(dev_month.year, dev_month.month));
    let mut out = BTreeSet::new();
    for &d in days.iter().filter(|d| valid.contains(d)) {
        let start = Day {
            day: d as u8,
            ..dev_month
        }
        .start()
            - shift;
        for t in [start, start + 86_399] {
            if (first..=last).contains(&t) {
                out.insert(Day::from_local(t).day);
            }
        }
    }
    out
}

/// The camera list the background queries need: key and how to connect.
pub type Cameras = Vec<(ChannelKey, LiveOpts)>;

impl Playback {
    pub fn new(cams: &Cameras, rt: &tokio::runtime::Handle, repaint: Repaint) -> Self {
        let pb = Self {
            shared: Arc::default(),
            day: None,
            month: None,
            playhead: 0,
            started: Instant::now(),
            speed: 1,
            paused: false,
            generation: 0,
            clock: pipeline::PlayClock::new(1, 0),
            view: (0.0, 86_400.0),
            last_pos: None,
            last_seen: None,
            seeking: None,
            pending_seek: None,
            pending_day: None,
            notice: None,
            show: [true; 4],
            selected: None,
            scroll_to_selected: false,
            scroll_near: None,
            list_view: (0.0, 0.0),
            start_at: None,
            choosing_start: None,
            follow: None,
            focus_request: None,
            select_request: None,
            fit: true,
            marks: [None, None],
            clip_request: None,
            reel: None,
            opened: Vec::new(),
            on_disk: Default::default(),
        };
        // Learn the device's clock first: it decides what "today" is.
        if let Some((_, opts)) = cams.first() {
            let shared = pb.shared.clone();
            let opts = opts.clone();
            shared.lock().unwrap().loading.insert("clock".into());
            rt.spawn(async move {
                // Keep trying until it works (nothing else can load without it), unless the
                // password was rejected or playback has closed (only this task holds
                // `shared` then).
                let offset = loop {
                    let guard = opts.guard.clone();
                    let r = retrying(&opts, |cam| {
                        let guard = guard.clone();
                        async move { pipeline::device_offset(&guard, &cam).await }
                    })
                    .await;
                    match r {
                        // A device without a clock setting: treat it as UTC.
                        Ok(o) => break o.unwrap_or(0),
                        Err(e) => {
                            let fatal = pipeline::is_fatal(&e);
                            shared.lock().unwrap().error = Some(format!("{e:#}"));
                            repaint();
                            if fatal || Arc::strong_count(&shared) == 1 {
                                return;
                            }
                            tokio::time::sleep(LOOKUP_RETRY).await;
                        }
                    }
                };
                // The timeline runs in the display zone (the computer's; this device's if
                // that couldn't be read). Each camera's lookups convert from its own.
                crate::clock::adopt_display_offset(offset);
                let mut s = shared.lock().unwrap();
                s.offset = Some(crate::clock::display_offset());
                s.error = None;
                s.loading.remove("clock");
                drop(s);
                repaint();
            });
        }
        pb
    }

    pub fn offset(&self) -> Option<i64> {
        self.shared.lock().unwrap().offset
    }

    /// One local day of footage for `NVRLINK_FAKE_PLAYBACK`. No connection: the calendar,
    /// the coloured marks and the event list render from this, while file clips keep
    /// playing in the tiles. The playhead sits a few minutes ago and the timeline is
    /// zoomed to a few hours around it, so the marks are wide enough to see.
    /// With `events_only`, the cameras record only events: each has a clip for some of
    /// them, one without a reason.
    pub fn seed_demo(&mut self, keys: &[ChannelKey], events_only: bool) {
        if keys.is_empty() {
            return;
        }
        let offset = clock::display_offset();
        let now = clock::now_local(offset);
        let today = Day::from_local(now);
        let yesterday = today.add_days(-1);
        let into = (now - today.start()).clamp(0, 86_399);
        // Stay on today. Early in the day there is less to show; the marks still
        // sit before the playhead.
        let play_into = if into > 25 * 60 {
            into - 20 * 60
        } else {
            (into.max(15 * 60) / 2).clamp(60, 86_399)
        };
        let playhead = today.start() + play_into;
        let len = 4.0 * 3600.0;
        let view_start = (play_into as f32 - len * 0.72).clamp(0.0, 86_400.0 - len);
        self.day = Some(today);
        self.month = Some(today.first_of_month());
        self.playhead = playhead;
        self.started = Instant::now();
        self.last_pos = None;
        self.last_seen = None;
        self.choosing_start = None;
        self.seeking = None;
        self.pending_seek = None;
        self.pending_day = None;
        self.notice = None;
        self.view = (view_start, len);
        self.fit = events_only;

        let kinds = [Kind::Person, Kind::Vehicle, Kind::Animal, Kind::Motion];
        let window_lo = today.start() + view_start as i64 + 10 * 60;
        let window_hi = playhead - 90;
        let span = (window_hi - window_lo).max(1);
        let nkeys = keys.len() as i64;

        let mut rec_today = HashMap::new();
        let mut rec_yest = HashMap::new();
        let mut ev_today = HashMap::new();
        let mut ev_yest = HashMap::new();
        for (i, key) in keys.iter().enumerate() {
            let i = i as i64;
            rec_today.insert(
                key.clone(),
                vec![demo_recording(today.start(), today.start() + 86_399)],
            );
            rec_yest.insert(
                key.clone(),
                vec![demo_recording(
                    yesterday.start(),
                    yesterday.start() + 86_399,
                )],
            );
            let mut evs = Vec::new();
            for k in 0..2 {
                let slot = (k * nkeys + i + 1) as f32 / (2.0 * nkeys as f32 + 1.0);
                let at = window_lo + (span as f32 * slot) as i64;
                let dur = 3 * 60 + k * 90;
                if at > today.start() && at + 30 < playhead {
                    evs.push(Event {
                        start: at,
                        end: (at + dur).min(playhead - 10).max(at + 30),
                        kind: kinds[(i as usize + k as usize) % kinds.len()],
                    });
                }
            }
            if evs.is_empty() {
                let at = today.start() + play_into.saturating_sub(3 * 60).max(30);
                evs.push(Event {
                    start: at,
                    end: at + 90,
                    kind: kinds[i as usize % kinds.len()],
                });
            }
            ev_today.insert(key.clone(), evs);
            let y_at = yesterday.start() + 19 * 3600 + i * 20 * 60;
            ev_yest.insert(
                key.clone(),
                vec![Event {
                    start: y_at,
                    end: y_at + 3 * 60,
                    kind: kinds[(i as usize + 2) % kinds.len()],
                }],
            );
        }

        if events_only {
            for (recs, evs) in [(&mut rec_today, &ev_today), (&mut rec_yest, &ev_yest)] {
                for (k, evs) in evs {
                    let mut clips = Vec::new();
                    for e in evs {
                        let (a, b) = (e.start - 5, e.start + 25);
                        clips.push(demo_clip(a, b, "md"));
                        clips.push(demo_clip(b + 90, b + 110, "other"));
                    }
                    recs.insert(k.clone(), clips);
                }
            }
        }

        // A burst, to play as a Moment.
        let burst = playhead - 8 * 60;
        if burst - 60 > today.start() {
            for (i, key) in keys.iter().enumerate() {
                let seen = moments::demo_burst(burst, i);
                if events_only {
                    let clips = seen.iter().map(|e| demo_clip(e.start, e.end, "md"));
                    rec_today.entry(key.clone()).or_default().extend(clips);
                }
                ev_today.entry(key.clone()).or_default().extend(seen);
            }
        }

        let mut dots = BTreeSet::new();
        for back in [0_i64, 1, 2, 4, 7, 11] {
            let d = today.add_days(-back);
            if d.year == today.year && d.month == today.month {
                dots.insert(d.day);
            }
        }
        let mut months = HashMap::new();
        months.insert(today.first_of_month(), dots);
        if yesterday.first_of_month() != today.first_of_month() {
            months
                .entry(yesterday.first_of_month())
                .or_default()
                .insert(yesterday.day);
        }

        let mut s = self.shared.lock().unwrap();
        s.offset = Some(offset);
        s.recordings.insert(today, rec_today);
        s.recordings.insert(yesterday, rec_yest);
        s.events.insert(today, ev_today);
        s.events.insert(yesterday, ev_yest);
        s.month_days.extend(months);
        s.empty_days.remove(&today);
        s.empty_days.remove(&yesterday);
        s.loading.clear();
        s.error = None;
    }

    /// Current playback position: what the tiles report, else extrapolated. New
    /// pipelines start here, so it must not run ahead of the tiles already playing.
    pub fn position(&self) -> i64 {
        if let Some(p) = self.last_pos {
            return p;
        }
        // Paused, or a seek still loading: nothing has played since the playhead.
        if self.paused || self.seeking.is_some() {
            return self.playhead;
        }
        // From the last reported position if there is one, else from when video came.
        // Rounded down, so the estimate never runs ahead of the picture.
        let (base, since) = self.last_seen.unwrap_or((self.playhead, self.started));
        let played = since.elapsed().as_secs_f64() * f64::from(self.speed);
        base + played.floor() as i64
    }

    /// The position the tiles on screen report this frame, if any. `playing`: with video
    /// from there on screen. Before that it is only where a camera's next footage starts,
    /// and a later day's doesn't count yet: another camera may have some before it.
    pub fn report_position(&mut self, pos: Option<i64>, playing: bool) {
        let day = |t| Day::from_local(t);
        let pos = pos.filter(|&p| playing || day(p) <= day(self.position()));
        match pos {
            Some(p) => {
                self.follow_day(p);
                self.last_pos = Some(p);
                self.last_seen = Some((p, Instant::now()));
            }
            None if self.paused => {}
            None => self.last_pos = None,
        }
    }

    /// Playback ran from the day shown into a later one (past midnight, or on to a next
    /// recording days later): the timeline and the calendar go with it. Before this the
    /// playhead left the timeline and the readout kept the old date, so the time seemed
    /// to fall back to 00:00. A day picked in the calendar while playback is on another
    /// one stays as picked.
    ///
    /// Only forwards. A seek to the first seconds of a day starts at the key frame before
    /// it, which can be late on the day before: that must not flip the timeline back.
    fn follow_day(&mut self, pos: i64) {
        let from = Day::from_local(self.last_seen.map_or(self.playhead, |(p, _)| p));
        let to = Day::from_local(pos);
        if to <= from || self.day != Some(from) {
            return;
        }
        self.day = Some(to);
        if self.month == Some(from.first_of_month()) {
            self.month = Some(to.first_of_month());
        }
        // A zoomed-in timeline moves to where the playhead is now.
        let (start, len) = self.view;
        let into = (pos - to.start()) as f32;
        if !(start..=start + len).contains(&into) {
            self.view.0 = (into - len * 0.1).clamp(0.0, 86_400.0 - len);
        }
    }

    /// A day was picked in the calendar: show it now, and play from its first recording
    /// once its list has loaded (see `update`).
    fn pick_day(&mut self, day: Day) {
        self.leave_reel();
        self.day = Some(day);
        self.pending_day = Some(day);
        self.fit = true;
        self.notice = None;
        // A click from before, still waiting its turn, would go back to its own day.
        self.pending_seek = None;
    }

    /// Seek, unless a previous seek is still loading: then remember `t` and apply it when
    /// video arrives (see [`Playback::settle`]).
    pub fn seek(&mut self, t: i64) {
        // Moving the playhead by hand leaves the selected event behind (`select` sets it
        // again after seeking), and the Moment.
        self.selected = None;
        self.leave_reel();
        // It also replaces the jump to a just-picked day's first recording. That jump
        // waits for the day's list, which takes a while with several cameras; left in
        // place, it took playback back to the start of the day seconds after this seek.
        self.pending_day = None;
        self.scroll_near = Some(t);
        if self.is_seeking() {
            self.pending_seek = Some(t);
            return;
        }
        self.seek_now(t);
    }

    /// Seek `by` seconds from here. A small step: the event list stays where the user
    /// scrolled it.
    fn skip(&mut self, by: i64) {
        // A day just picked is loading: from "here" would go back to the day before it.
        if self.pending_day.is_some() {
            return;
        }
        let near = self.scroll_near;
        self.seek(self.position() + by);
        self.scroll_near = near;
    }

    /// The event list isn't shown: it must not jump to an old position when it opens.
    pub fn event_list_closed(&mut self) {
        self.scroll_near = None;
        self.scroll_to_selected = false;
    }

    /// The time the event list should scroll to now, if any. While events are loading the
    /// request stays: the one it is for may not be there yet. `scrolled`: the user is
    /// scrolling the list, which ends it.
    fn take_scroll(&mut self, scrolled: bool) -> Option<i64> {
        if scrolled {
            self.scroll_near = None;
        }
        if self.busy() {
            return self.scroll_near;
        }
        self.scroll_near.take()
    }

    /// False while the start position is still being chosen: no pipelines should run.
    pub fn ready(&self) -> bool {
        self.day.is_some() && self.choosing_start.is_none()
    }

    pub fn is_seeking(&self) -> bool {
        self.seeking
            .is_some_and(|s| s.elapsed() < std::time::Duration::from_secs(8))
    }

    /// Called every frame with whether a camera on screen is showing video from the
    /// current seek; releases queued clicks.
    pub fn settle(&mut self, video: bool) {
        if let Some(since) = self.seeking
            && (video || !self.is_seeking())
        {
            self.seeking = None;
            // Playback really starts now: extrapolate from here, not from the click.
            // (A seek that timed out without video has nothing playing to follow.)
            if video {
                self.started = Instant::now();
                log::debug!(
                    target: "nvrlink::pipeline",
                    "seek: first picture {} ms after the click",
                    since.elapsed().as_millis()
                );
            }
            if let Some(t) = self.pending_seek.take() {
                self.seek_now(t);
            }
        }
    }

    fn seek_now(&mut self, t: i64) {
        // An explicit position settles any pending choice of start.
        self.choosing_start = None;
        self.notice = None;
        if !self.paused {
            self.seeking = Some(Instant::now());
        }
        self.playhead = t;
        self.started = Instant::now();
        self.last_pos = None;
        self.last_seen = None;
        self.generation += 1;
        self.clock = pipeline::PlayClock::new(self.speed, t);
        let day = Day::from_local(t);
        if self.day != Some(day) {
            self.day = Some(day);
            self.month = Some(day.first_of_month());
            self.fit = true;
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        if paused == self.paused {
            return;
        }
        if paused {
            self.playhead = self.position();
            self.paused = true;
        } else {
            self.paused = false;
            let p = self.playhead;
            self.seek_now(p);
        }
    }

    pub fn set_speed(&mut self, speed: u32) {
        if speed != self.speed {
            self.speed = speed;
            let p = self.position();
            self.seek_now(p);
        }
    }

    /// Called every frame: pick a starting point once the clock is known, and fetch the
    /// calendar and recordings that the UI needs.
    pub fn update(&mut self, cams: &Cameras, rt: &tokio::runtime::Handle, repaint: &Repaint) {
        let Some(offset) = self.offset() else { return };
        if self.day.is_none() {
            match self.start_at.take() {
                Some(t) => self.seek_now(t),
                None => {
                    // Fetch today's recordings first (see `safe_start`); show the
                    // provisional position on the timeline meanwhile.
                    let now = clock::now_local(offset);
                    let today = Day::from_local(now);
                    self.playhead = now - 300;
                    self.day = Some(today);
                    self.month = Some(today.first_of_month());
                    self.choosing_start = Some(Instant::now());
                }
            }
        }
        if let Some(since) = self.choosing_start {
            let day = self.day.expect("set with choosing_start");
            let ends = {
                let s = self.shared.lock().unwrap();
                let loaded =
                    s.recordings.contains_key(&day) && !s.loading.contains(&format!("day {day:?}"));
                loaded.then(|| {
                    s.recordings[&day]
                        .values()
                        .filter_map(|recs| recs.iter().map(|r| from_xml(&r.end)).max())
                        .collect::<Vec<_>>()
                })
            };
            // Don't wait forever on a slow search: fall back to five minutes ago.
            if ends.is_some() || since.elapsed() > std::time::Duration::from_secs(8) {
                self.choosing_start = None;
                let now = clock::now_local(offset);
                self.seek_now(safe_start(now, &ends.unwrap_or_default()));
            }
        }
        if let Some(day) = self.pending_day {
            let loaded = {
                let s = self.shared.lock().unwrap();
                s.recordings.contains_key(&day) && !s.loading.contains(&format!("day {day:?}"))
            };
            if loaded {
                self.pending_day = None;
                match self.first_recording(day) {
                    Some(t) => {
                        self.seeking = None;
                        self.pending_seek = None;
                        self.seek_now(t);
                    }
                    None => {
                        self.notice = Some(format!(
                            "No recordings on {} {} for these cameras.",
                            day.day,
                            &MONTHS[day.month as usize - 1][..3]
                        ));
                    }
                }
            }
        }
        if let Some(m) = self.month {
            self.fetch_month(m, cams, rt, repaint);
        }
        let mut days = self.list_days();
        // A Moment's list stays as it was while playback goes back over midnight.
        days.extend(self.day.filter(|d| !days.contains(d)));
        for d in days {
            self.fetch_day(d, cams, rt, repaint);
        }
    }

    /// The device's today, once its clock is known.
    fn today(&self) -> Option<Day> {
        self.offset().map(|o| Day::from_local(clock::now_local(o)))
    }

    /// The days the event list covers: the selected day, and on today the day before too
    /// (the list shows the last 24 hours, so the evening's events don't vanish at midnight).
    fn list_days(&self) -> Vec<Day> {
        if let Some(r) = &self.reel {
            return r.days().to_vec();
        }
        match self.day {
            Some(d) if Some(d) == self.today() => vec![d, d.add_days(-1)],
            Some(d) => vec![d],
            None => vec![],
        }
    }

    fn fetch_month(
        &self,
        month: Day,
        cams: &Cameras,
        rt: &tokio::runtime::Handle,
        repaint: &Repaint,
    ) {
        let tag = format!("month {month:?}");
        {
            let mut s = self.shared.lock().unwrap();
            if s.loading.contains(&tag) || (s.month_days.contains_key(&month) && !s.due(&tag)) {
                return;
            }
            s.loading.insert(tag.clone());
        }
        let (shared, cams, repaint) = (self.shared.clone(), cams.clone(), repaint.clone());
        rt.spawn(async move {
            let mut days = BTreeSet::new();
            let mut failed = None;
            for (_, opts) in &cams {
                let guard = opts.guard.clone();
                match retrying(opts, |cam| {
                    let guard = guard.clone();
                    async move {
                        // The device's own months covering this display month (two when
                        // its clock is in another zone), as fetch_day does for days. The
                        // dots are a guide: without the clock they go unshifted rather than
                        // not at all.
                        let shift = match pipeline::shift(&guard, &cam).await {
                            Ok(s) => s,
                            Err(e) => {
                                log::info!("month {month:?}: no device clock ({e:#}); unshifted");
                                0
                            }
                        };
                        let mut found = BTreeSet::new();
                        for dm in device_months(month, shift) {
                            let last = dm.add_months(1).start() - 1;
                            // Searches take turns with playback set-ups on the connection.
                            let _turn = guard.replay_turn().await;
                            let d = cam.record_days(to_xml(dm.start()), to_xml(last)).await?;
                            found.extend(to_display_days(month, dm, &d, shift));
                        }
                        Ok(found)
                    }
                })
                .await
                {
                    Ok(d) => days.extend(d),
                    Err(e) => failed = Some(e),
                }
            }
            let again = failed.is_some();
            {
                let mut s = shared.lock().unwrap();
                // When every camera answered, this is the whole truth (footage can be
                // overwritten); when some failed, keep what earlier rounds found for them.
                if failed.is_some() {
                    s.month_days.entry(month).or_default().extend(days);
                } else {
                    s.month_days.insert(month, days);
                }
                s.finished(&tag, failed);
            }
            repaint();
            if again {
                // Wake the UI to fetch it again (it may be idle).
                tokio::time::sleep(LOOKUP_RETRY).await;
                repaint();
            }
        });
    }

    fn fetch_day(&self, day: Day, cams: &Cameras, rt: &tokio::runtime::Handle, repaint: &Repaint) {
        let tag = format!("day {day:?}");
        {
            let mut s = self.shared.lock().unwrap();
            if s.loading.contains(&tag) || (s.recordings.contains_key(&day) && !s.due(&tag)) {
                return;
            }
            s.loading.insert(tag.clone());
            s.recordings.entry(day).or_default();
        }
        let (shared, cams, repaint) = (self.shared.clone(), cams.clone(), repaint.clone());
        rt.spawn(async move {
            let mut failed = None;
            for (key, opts) in &cams {
                let stream = opts.stream;
                let guard = opts.guard.clone();
                let found = retrying(opts, |cam| {
                    let guard = guard.clone();
                    async move {
                        // The device's own days covering this display day (two when its
                        // clock is in another zone).
                        let shift = pipeline::shift(&guard, &cam).await?;
                        let (a, b) = (day.start() + shift, day.start() + 86_399 + shift);
                        let mut recs = Vec::new();
                        let mut alarms = Some(Vec::new());
                        let mut d = Day::from_local(a);
                        while d.start() <= b {
                            let (from, to) = (to_xml(d.start()), to_xml(d.start() + 86_399));
                            // Searches take turns with playback set-ups on the connection.
                            let _turn = guard.replay_turn().await;
                            recs.extend(cam.search_recordings(stream, from, to).await?);
                            // Events are extra: a failed event search still shows the
                            // footage.
                            match (cam.search_alarms(from, to).await.ok(), &mut alarms) {
                                (Some(found), Some(all)) => all.extend(found),
                                _ => alarms = None,
                            }
                            d = d.add_days(1);
                        }
                        Ok((
                            to_display_recordings(recs, shift, day),
                            alarms.map(|al| {
                                al.into_iter()
                                    .filter_map(|a| {
                                        let s = from_xml(a.start_time.as_ref()?) - shift;
                                        let e = from_xml(a.end_time.as_ref()?) - shift;
                                        Some(Event {
                                            start: s,
                                            end: e,
                                            kind: Kind::of(a.alarm_type.as_deref().unwrap_or("")),
                                        })
                                    })
                                    .filter(|ev| {
                                        ev.end >= day.start() && ev.start <= day.start() + 86_399
                                    })
                                    .collect::<Vec<Event>>()
                            }),
                        ))
                    }
                })
                .await;
                let (recs, alarms) = match found {
                    Ok(v) => v,
                    Err(e) => {
                        failed = Some(e);
                        continue;
                    }
                };
                {
                    let mut s = shared.lock().unwrap();
                    s.recordings
                        .entry(day)
                        .or_default()
                        .insert(key.clone(), recs);
                    drop(s);
                    repaint();
                }
                if let Some(events) = alarms {
                    shared
                        .lock()
                        .unwrap()
                        .events
                        .entry(day)
                        .or_default()
                        .insert(key.clone(), events);
                    repaint();
                }
            }
            let again = failed.is_some();
            {
                let mut s = shared.lock().unwrap();
                let none = s
                    .recordings
                    .get(&day)
                    .is_none_or(|m| m.values().all(Vec::is_empty));
                // A camera that couldn't be asked may have footage: not "no recordings".
                if none && !again {
                    s.empty_days.insert(day);
                }
                s.finished(&tag, failed);
            }
            repaint();
            if again {
                tokio::time::sleep(LOOKUP_RETRY).await;
                repaint();
            }
        });
    }

    /// Forget cached recordings so they are fetched again (e.g. today keeps growing).
    pub fn refresh(&mut self) {
        let mut s = self.shared.lock().unwrap();
        if let Some(d) = self.day {
            s.recordings.remove(&d);
            s.events.remove(&d);
        }
        if let Some(m) = self.month {
            s.month_days.remove(&m);
        }
    }

    pub fn busy(&self) -> bool {
        !self.shared.lock().unwrap().loading.is_empty()
    }

    // ---- widgets -------------------------------------------------------------------

    /// Month calendar; days with footage are highlighted. Returns true if a day was picked.
    pub fn calendar(&mut self, ui: &mut egui::Ui) {
        let Some(month) = self.month else {
            ui.weak("Reading the recorder's clock…");
            return;
        };
        let today = self.offset().map(|o| Day::from_local(clock::now_local(o)));
        let s = self.shared.lock().unwrap();
        let days = s.month_days.get(&month).cloned();
        let empty = s.empty_days.clone();
        let error = s.error.clone();
        drop(s);

        ui.horizontal(|ui| {
            if ui
                .small_button("‹")
                .on_hover_text("Previous month")
                .clicked()
            {
                self.month = Some(month.add_months(-1));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("›").on_hover_text("Next month").clicked() {
                    self.month = Some(month.add_months(1));
                }
                ui.centered_and_justified(|ui| {
                    ui.strong(format!(
                        "{} {}",
                        MONTHS[month.month as usize - 1],
                        month.year
                    ));
                });
            });
        });
        let cell = ((ui.available_width() - 6.0) / 7.0).clamp(18.0, 34.0);
        egui::Grid::new("calendar")
            .spacing([1.0, 1.0])
            .min_col_width(cell)
            .show(ui, |ui| {
                for d in ["M", "T", "W", "T", "F", "S", "S"] {
                    ui.centered_and_justified(|ui| ui.weak(d));
                }
                ui.end_row();
                let first = month.weekday();
                for _ in 0..first {
                    ui.label("");
                }
                let n = clock::days_in_month(month.year, month.month);
                for d in 1..=n {
                    let day = Day { day: d, ..month };
                    let has = (days.as_ref().is_some_and(|s| s.contains(&d))
                        && !empty.contains(&day))
                        || Some(day) == today;
                    let selected = self.day == Some(day);
                    let (rect, resp) = ui.allocate_exact_size(vec2(cell, 20.0), Sense::click());
                    let p = ui.painter();
                    if selected {
                        p.rect_filled(rect, 3.0, ACCENT);
                    } else if resp.hovered() {
                        p.rect_filled(rect, 3.0, Color32::from_gray(55));
                    }
                    let color = if selected {
                        Color32::WHITE
                    } else if has {
                        Color32::from_gray(230)
                    } else {
                        Color32::from_gray(95)
                    };
                    p.text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        d,
                        FontId::proportional(12.0),
                        color,
                    );
                    if has && !selected {
                        p.circle_filled(rect.center_bottom() - vec2(0.0, 2.5), 1.6, ACCENT);
                    }
                    if resp.clicked() {
                        self.pick_day(day);
                    }
                    if (u32::from(first) + u32::from(d)) % 7 == 0 {
                        ui.end_row();
                    }
                }
            });
        if days.is_none() {
            ui.weak("Looking for recordings…");
        }
        if let Some(e) = error {
            ui.colored_label(Color32::from_rgb(255, 140, 120), e);
        }
    }

    fn first_recording(&self, day: Day) -> Option<i64> {
        let s = self.shared.lock().unwrap();
        s.recordings
            .get(&day)?
            .values()
            .flatten()
            .map(|r| from_xml(&r.start).max(day.start()))
            .min()
    }

    /// The event list for these cameras on the selected day (see [`list_items`]).
    pub fn items(&self, rows: &[(ChannelKey, String)]) -> Vec<Item> {
        self.items_within(rows, &self.list_days(), self.list_since())
    }

    /// From when the list covers events, when that isn't a whole day.
    fn list_since(&self) -> Option<i64> {
        if let Some(r) = &self.reel {
            return r.since();
        }
        let now = clock::now_local(self.offset()?);
        (self.list_days().len() > 1).then_some(now - 86_400)
    }

    /// Whether these days' lists have arrived.
    fn are_listed(&self, days: &[Day]) -> bool {
        let s = self.shared.lock().unwrap();
        days.iter()
            .all(|d| s.recordings.contains_key(d) && !s.loading.contains(&format!("day {d:?}")))
    }

    fn items_within(
        &self,
        rows: &[(ChannelKey, String)],
        days: &[Day],
        since: Option<i64>,
    ) -> Vec<Item> {
        let s = self.shared.lock().unwrap();
        let (no_events, no_recordings) = (HashMap::new(), HashMap::new());
        let found: Vec<Found> = days
            .iter()
            .map(|d| {
                (
                    s.events.get(d).unwrap_or(&no_events),
                    s.recordings.get(d).unwrap_or(&no_recordings),
                )
            })
            .collect();
        recent_items(rows, &found, &self.show, since)
    }

    /// Restart from the current position with fresh pipelines, keeping the selected event.
    pub fn resume(&mut self) {
        self.leave_reel();
        let selected = self.selected.take();
        let p = self.position();
        // The pipelines of any seek still loading are gone: restart right away.
        self.seeking = None;
        self.pending_seek = None;
        self.seek_now(p);
        self.selected = selected;
    }

    /// Play from device-local time `t` (e.g. an alert), on whatever day it falls.
    pub fn open_at(&mut self, t: i64) {
        self.leave_reel();
        self.selected = None;
        self.pending_day = None;
        if self.day.is_some() {
            // Straight there, replacing any seek still loading.
            self.seeking = None;
            self.pending_seek = None;
            self.seek_now(t);
        } else {
            self.start_at = Some(t);
        }
    }

    /// Mark the clip's start (`end` false) or end at the playhead.
    pub fn mark(&mut self, end: bool) {
        let pos = self.position();
        self.marks[usize::from(end)] = Some(pos);
        // Marks the wrong way round: the other one goes.
        if let [Some(a), Some(b)] = self.marks
            && b <= a
        {
            self.marks[usize::from(!end)] = None;
        }
    }

    /// What "Save clip" saves: the marked range, else a minute around the playhead (a
    /// single mark: from it to the playhead, or a minute from it).
    pub fn clip_range(&self) -> (i64, i64) {
        let pos = self.position();
        match self.marks {
            [Some(a), Some(b)] => (a, b),
            [Some(a), None] => (a, if pos > a { pos } else { a + 60 }),
            [None, Some(b)] => (if pos < b { pos } else { b - 60 }, b),
            [None, None] => (pos - 30, pos + 30),
        }
    }

    fn save_clip(&mut self) {
        let (a, b) = self.clip_range();
        self.request_clip(None, a, b);
    }

    /// Ask the app to save `a..=b` of `key` (None: the selected camera), or say why not.
    fn request_clip(&mut self, key: Option<ChannelKey>, a: i64, b: i64) {
        if b - a > crate::fetch::MAX_SECS {
            self.notice = Some("Clips are limited to an hour: mark a shorter range".into());
            return;
        }
        self.clip_request = Some((key, a, b));
    }

    /// Each of `rows`' footage on `day`, as far as it is listed; cameras without any are
    /// left out.
    fn footage(
        &self,
        rows: &[(ChannelKey, String)],
        day: Day,
    ) -> Vec<(ChannelKey, Vec<(i64, i64)>)> {
        let s = self.shared.lock().unwrap();
        let Some(recs) = s.recordings.get(&day) else {
            return Vec::new();
        };
        rows.iter()
            .filter_map(|(k, _)| Some((k.clone(), stretches(recs.get(k)?))))
            .filter(|(_, v)| !v.is_empty())
            .collect()
    }

    /// What a pick at `t` on the timeline row of camera `row` plays (`None`: not on a row,
    /// any camera's footage will do). See [`aim`].
    fn aim_at(&self, rows: &[(ChannelKey, String)], row: Option<usize>, t: i64) -> Aim {
        let footage = self.footage(rows, Day::from_local(t));
        // A camera without any footage that day has nothing to offer: the others' counts.
        let own = row
            .and_then(|i| rows.get(i))
            .and_then(|(k, _)| footage.iter().position(|(f, _)| f == k));
        aim(own.map_or(&footage[..], |i| &footage[i..=i]), t)
    }

    /// Play `item` from just before it starts, and mark it selected.
    pub fn select(&mut self, item: &Item) {
        // Not from before its own footage: that could be the end of the clip before.
        let rows = [(item.key.clone(), item.camera.clone())];
        let aim = self.aim_at(&rows, Some(0), item.start);
        let at = match &aim.instead {
            None => {
                let begins = self
                    .footage(&rows, Day::from_local(item.start))
                    .first()
                    .and_then(|(_, v)| v.iter().find(|(a, b)| (*a..*b).contains(&item.start)))
                    .map_or(i64::MIN, |&(a, _)| a);
                (item.start - 2).max(begins)
            }
            Some(_) => aim.at,
        };
        self.follow = Some(item.key.clone());
        self.seek(at);
        self.selected = Some(item.clone());
        self.scroll_to_selected = true;
        self.select_request = Some(item.key.clone());
        // Within a few seconds it is the same footage, give or take the event's own times.
        if aim.instead.is_some() && (at - item.start).abs() > 5 {
            self.notice = Some("That event has no recording: playing the nearest".into());
        }
    }

    /// The event picked in the list, on the timeline or with ↑ / ↓; none after any other seek.
    pub fn picked(&self) -> Option<crate::event_clips::EventId> {
        let it = self.selected.as_ref()?;
        Some((it.key.clone(), it.start, it.end))
    }

    /// A camera's recordings on the days the event list covers (start, end).
    pub fn listed_recordings(&self, key: &str) -> Vec<(i64, i64)> {
        // (This locks `shared` too.)
        let days = self.list_days();
        let s = self.shared.lock().unwrap();
        let recs = days.iter().filter_map(|d| s.recordings.get(d)?.get(key));
        recs.flatten()
            .map(|r| (from_xml(&r.start), from_xml(&r.end)))
            .collect()
    }

    fn is_selected(&self, item: &Item) -> bool {
        self.selected
            .as_ref()
            .is_some_and(|s| s.key == item.key && s.start == item.start)
    }

    /// The selected event's row. Two kinds can start together, so the kinds count too;
    /// but a clip may get more of them while the day's events load.
    fn selected_row(&self, items: &[Item]) -> Option<usize> {
        let kinds = self.selected.as_ref().map(|s| &s.kinds);
        let same = |i: &Item| self.is_selected(i) && Some(&i.kinds) == kinds;
        let found = items.iter().position(same);
        found.or_else(|| items.iter().position(|i| self.is_selected(i)))
    }

    /// Playback ran on from the selected event into another one: that is the selected one
    /// now. So the highlight and ↑ / ↓ go by what is on screen.
    fn follow_event(&mut self, items: &[Item]) {
        // A Moment has its own order.
        if self.in_reel() {
            return;
        }
        let pos = self.position();
        let Some(Item {
            key, start, end, ..
        }) = &self.selected
        else {
            return;
        };
        if self.is_seeking() || pos <= (*end).max(start + 3) {
            return;
        }
        let playing = |i: &&Item| i.start > *start && (i.start..=i.end).contains(&pos);
        let next = items
            .iter()
            .filter(playing)
            .max_by_key(|i| (i.key == *key, i.start));
        if let Some(i) = next {
            self.selected = Some(i.clone());
        }
    }

    /// Step to the next event in time (`later`) or the previous one: from the selected
    /// event if there is one, otherwise from the playhead.
    pub fn step_event(&mut self, rows: &[(ChannelKey, String)], later: bool) {
        if self.step_in_reel(later) {
            return;
        }
        let rows = &self.listed_rows(rows);
        let items = self.items(rows); // newest first
        self.follow_event(&items);
        if items.is_empty() {
            self.notice = Some("No events to show".into());
            return;
        }
        let target = match self.selected_index(&items) {
            // Newest first: later in time is up the list.
            Some(i) if later => i.checked_sub(1),
            Some(i) => (i + 1 < items.len()).then_some(i + 1),
            None => {
                let pos = self.position();
                if later {
                    items.iter().rposition(|i| i.start - 2 > pos + 1)
                } else {
                    items.iter().position(|i| i.start - 2 < pos - 3)
                }
            }
        };
        match target {
            Some(t) => self.step_to(rows, &items, t),
            None => {
                self.notice = Some(if later {
                    "No later events".into()
                } else {
                    "No earlier events".into()
                });
            }
        }
    }

    /// A row's time in the event list, with its date when that isn't the day shown.
    fn list_time(&self, t: i64) -> String {
        let d = Day::from_local(t);
        if self.day == Some(d) {
            return hms(t);
        }
        let month = &MONTHS[d.month as usize - 1][..3];
        format!("{} {month} {}", d.day, hms(t))
    }

    /// The right-hand event list: filters, then one row per event, newest first, of the
    /// cameras on screen. Click a row to play it, double-click to watch its camera alone;
    /// the selected row (or the one playing) is highlighted.
    pub fn event_list(&mut self, ui: &mut egui::Ui, rows: &[(ChannelKey, String)]) {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.strong("Events");
            if self.list_days().len() > 1 {
                ui.weak("last 24 hours");
            } else if let Some(d) = self.day {
                ui.weak(format!("{} {}", d.day, &MONTHS[d.month as usize - 1][..3]));
            }
            if self.busy() {
                ui.spinner();
            }
        });
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            for k in [Kind::Person, Kind::Vehicle, Kind::Animal, Kind::Motion] {
                let on = self.show[k.index()];
                let text = egui::RichText::new(format!("■ {}", k.label())).color(if on {
                    k.color()
                } else {
                    Color32::from_gray(90)
                });
                if ui
                    .selectable_label(on, text)
                    .on_hover_text("Show or hide these events")
                    .clicked()
                {
                    self.show[k.index()] = !on;
                }
            }
        });
        ui.add_space(4.0);
        let rows = &self.listed_rows(rows);
        let items = self.items(rows);
        self.follow_event(&items);
        // What the list shows: a row for each event, or one for a Moment.
        let list = self.list_of(&items);
        let row_of = |n: usize| moments::row_of(&list, n);
        let several = rows.len() > 1;
        ui.weak(match items.len() {
            0 if self.busy() => "Loading events…".to_owned(),
            0 => "No events to show".to_owned(),
            1 => "1 event · ↑/↓ to step".to_owned(),
            n => format!("{n} events · ↑/↓ to step"),
        });
        ui.separator();
        let pos = self.position();
        let playing = items
            .iter()
            .position(|i| (i.start - 2..=i.end.max(i.start + 3)).contains(&pos));
        let current = self.selected_index(&items).or(playing).and_then(row_of);
        let scrolled = ui.ui_contains_pointer() && ui.input(|i| i.smooth_scroll_delta.y != 0.0);
        let near = self.take_scroll(scrolled);
        let scroll_to = if std::mem::take(&mut self.scroll_to_selected) {
            current
        } else {
            near.and_then(|t| nearest(&items, t)).and_then(row_of)
        };
        let row_h = 36.0;
        let mut clicked = None;
        let mut alone = None;
        let mut moment = None;
        let mut area = egui::ScrollArea::vertical().auto_shrink([false, false]);
        if let Some(i) = scroll_to {
            // `show_rows` lays out only the rows on screen, so a row further down cannot
            // scroll itself into view: set the offset that centres row `i` instead.
            // One already on screen stays where it is, under the pointer that clicked it.
            let top = i as f32 * (row_h + ui.spacing().item_spacing.y);
            let (offset, height) = self.list_view;
            if top < offset || top + row_h > offset + height {
                let view = ui.available_height();
                area = area.vertical_scroll_offset((top - (view - row_h) / 2.0).max(0.0));
            }
        }
        let shown = area.show_rows(ui, row_h, list.len(), |ui, range| {
            for i in range {
                let selected = current == Some(i);
                let (it, inside) = match &list[i] {
                    moments::Row::Event { item, inside } => (&items[*item], *inside),
                    moments::Row::Moment(r) => {
                        let events = &items[r.clone()];
                        let click = self.moment_row(ui, row_h, events, selected, several);
                        moment = click.map(|c| (c, r.clone())).or(moment.take());
                        continue;
                    }
                };
                let (mut rect, resp) =
                    ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::click());
                if inside {
                    rect.min.x += 14.0;
                }
                let p = ui.painter();
                if selected {
                    p.rect_filled(rect, 4.0, ACCENT.gamma_multiply(0.35));
                } else if resp.hovered() {
                    p.rect_filled(rect, 4.0, Color32::from_white_alpha(12));
                }
                p.rect_filled(
                    Rect::from_min_size(rect.min + vec2(4.0, 6.0), vec2(4.0, row_h - 12.0)),
                    2.0,
                    it.color(),
                );
                p.text(
                    rect.min + vec2(16.0, 4.0),
                    Align2::LEFT_TOP,
                    format!("{}  {}", self.list_time(it.start), it.label()),
                    FontId::proportional(13.0),
                    Color32::from_gray(225),
                );
                let dur = (it.end - it.start).max(1);
                p.text(
                    rect.min + vec2(16.0, 20.0),
                    Align2::LEFT_TOP,
                    if several {
                        format!("{} · {}", it.camera, duration(dur))
                    } else {
                        duration(dur)
                    },
                    FontId::proportional(11.5),
                    Color32::from_gray(150),
                );
                let here = self.on_disk.contains(&(it.key.clone(), it.start, it.end));
                if here {
                    crate::event_clips::mark(p, rect);
                }
                if several && resp.double_clicked() {
                    alone = Some(it.key.clone());
                } else if resp.clicked() {
                    clicked = Some(it.clone());
                }
                resp.context_menu(|ui| {
                    if ui
                        .button("Save clip")
                        .on_hover_text("This event in HD, with 5 s either side")
                        .clicked()
                    {
                        self.request_clip(
                            Some(it.key.clone()),
                            it.start - 5,
                            it.end.max(it.start) + 5,
                        );
                        ui.close();
                    }
                });
                let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                let resp = if here {
                    resp.on_hover_text("On this computer: plays at once")
                } else {
                    resp
                };
                if several {
                    resp.on_hover_text("Double-click to watch this camera alone");
                }
            }
        });
        self.list_view = (shown.state.clamped_offset().y, shown.inner_rect.height());
        if let Some(it) = clicked {
            self.select(&it);
        }
        match moment {
            Some((moments::Click::Play, r)) => self.play_moment(rows, &items[r]),
            Some((moments::Click::Alone, r)) => alone = Some(items[r.end - 1].key.clone()),
            Some((moments::Click::Open, r)) => self.toggle_open(&items[r]),
            None => {}
        }
        // (Its first click already plays it.)
        if alone.is_some() {
            self.focus_request = alone;
        }
    }

    pub fn controls(&mut self, ui: &mut egui::Ui, rows: &[(ChannelKey, String)]) {
        ui.horizontal(|ui| {
            let pos = self.position();
            if ui
                .button("⏪ 30 s")
                .on_hover_text("Back 30 seconds")
                .clicked()
            {
                self.skip(-30);
            }
            let play = if self.paused { "▶ Play" } else { "⏸ Pause" };
            if ui.button(play).clicked() {
                self.set_paused(!self.paused);
            }
            if ui
                .button("30 s ⏩")
                .on_hover_text("Forward 30 seconds")
                .clicked()
            {
                self.skip(30);
            }
            ui.separator();
            for &sp in SPEEDS {
                if ui
                    .selectable_label(self.speed == sp, format!("{sp}×"))
                    .on_hover_text("Playback speed")
                    .clicked()
                {
                    self.set_speed(sp);
                }
            }
            ui.separator();
            if self.day.is_some() {
                // The playhead's own date, which isn't always the day shown: another day
                // may have been picked in the calendar (still loading, or without
                // recordings) while playback carries on where it was.
                let d = Day::from_local(pos);
                ui.strong(format!(
                    "{} {} {}  {}",
                    d.day,
                    &MONTHS[d.month as usize - 1][..3],
                    d.year,
                    hms(pos)
                ));
            }
            ui.separator();
            if ui
                .button("◀ Event")
                .on_hover_text("Previous event on the cameras shown (↓)")
                .clicked()
            {
                self.step_event(rows, false);
            }
            if ui
                .button("Event ▶")
                .on_hover_text("Next event on the cameras shown (↑)")
                .clicked()
            {
                self.step_event(rows, true);
            }
            ui.separator();
            if ui
                .button("[ In")
                .on_hover_text("Mark where a clip starts (I)")
                .clicked()
            {
                self.mark(false);
            }
            if ui
                .button("Out ]")
                .on_hover_text("Mark where a clip ends (O)")
                .clicked()
            {
                self.mark(true);
            }
            let (a, b) = self.clip_range();
            let marked = self.marks.iter().any(Option::is_some);
            let tip = format!(
                "Save {}–{} ({}) of the selected camera, in HD, to {}",
                hms(a),
                hms(b),
                duration((b - a).max(1)),
                crate::fetch::clips_dir().display()
            );
            if ui
                .button(if marked {
                    format!("Save clip ({})", duration((b - a).max(1)))
                } else {
                    "Save clip".to_owned()
                })
                .on_hover_text(if marked {
                    tip
                } else {
                    format!("{tip}\nMark a start and end (I / O) to choose the range")
                })
                .clicked()
            {
                self.save_clip();
            }
            if marked
                && ui
                    .small_button("×")
                    .on_hover_text("Clear the marks")
                    .clicked()
            {
                self.marks = [None, None];
            }
            if let Some(n) = &self.notice {
                ui.colored_label(Color32::from_rgb(255, 200, 120), n);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let hint = "Or scroll over the timeline, to zoom where the pointer is";
                if ui.button("Zoom out").on_hover_text(hint).clicked() {
                    self.zoom_button(2.0, (pos - self.day_start()) as f32);
                }
                if ui.button("Zoom in").on_hover_text(hint).clicked() {
                    self.zoom_button(0.5, (pos - self.day_start()) as f32);
                }
                if ui
                    .button("⟳")
                    .on_hover_text("Reload the recordings list")
                    .clicked()
                {
                    self.refresh();
                }
                if self.busy() {
                    ui.spinner();
                }
            });
        });
    }

    /// A time was picked on the timeline, on the row of camera `row` if on one: play what
    /// it has there, or its nearest footage.
    fn pick_time(&mut self, rows: &[(ChannelKey, String)], row: Option<usize>, t: i64) {
        // Picked by what is on screen: don't zoom elsewhere now.
        self.fit = false;
        let aim = self.aim_at(rows, row, t);
        self.follow = match aim.instead {
            Some((key, _)) => Some(key),
            None => row.and_then(|i| rows.get(i)).map(|(k, _)| k.clone()),
        };
        self.seek(aim.at);
    }

    fn day_start(&self) -> i64 {
        self.day.map_or(0, Day::start)
    }

    /// The zoom buttons: around the playhead (at `playhead` seconds into the day) while it
    /// is in view, else around the middle of what is, rather than jump away from it.
    fn zoom_button(&mut self, factor: f32, playhead: f32) {
        let (start, len) = self.view;
        let t = if (start..=start + len).contains(&playhead) {
            playhead
        } else {
            start + len / 2.0
        };
        self.zoom_around(factor, t);
    }

    /// Zoom by `factor` with `t` (seconds into the day) staying where it is on screen, so
    /// that what the pointer is on can be zoomed in on.
    fn zoom_around(&mut self, factor: f32, t: f32) {
        self.fit = false;
        let (start, old) = self.view;
        let len = (old * factor).clamp(300.0, 86_400.0);
        let start = (t - (t - start) * len / old).clamp(0.0, 86_400.0 - len);
        self.view = (start, len);
    }

    /// Move the view by a part of its own width.
    fn pan(&mut self, part: f32) {
        self.fit = false;
        let (start, len) = self.view;
        self.view.0 = (start + part * len).clamp(0.0, 86_400.0 - len);
    }

    /// Show the part of the day that has footage, and the playhead: a few clips in an
    /// evening were specks on a whole day's timeline. Once, when the day's list has
    /// loaded, unless the user has zoomed or picked a time before that.
    fn fit_view(&mut self, rows: &[(ChannelKey, String)], day: Day) {
        /// Not closer than this: the surroundings tell where in the day it is.
        const SHORTEST: f32 = 3_600.0;
        if !self.fit {
            return;
        }
        {
            let s = self.shared.lock().unwrap();
            if !s.recordings.contains_key(&day) || s.loading.contains(&format!("day {day:?}")) {
                // Meanwhile the whole day, not the part of another one.
                self.view = (0.0, 86_400.0);
                return;
            }
        }
        self.fit = false;
        let into = |t: i64| (t - day.start()).clamp(0, 86_400) as f32;
        let footage = self.footage(rows, day);
        let spans = footage.iter().flat_map(|(_, v)| v);
        let Some((lo, hi)) = spans.fold(None, |r: Option<(f32, f32)>, &(a, b)| {
            let (lo, hi) = r.unwrap_or((f32::MAX, 0.0));
            Some((lo.min(into(a)), hi.max(into(b))))
        }) else {
            self.view = (0.0, 86_400.0);
            return;
        };
        let pos = self.position();
        let (lo, hi) = if Day::from_local(pos) == day {
            (lo.min(into(pos)), hi.max(into(pos)))
        } else {
            (lo, hi)
        };
        let len = ((hi - lo) * 1.1).clamp(SHORTEST, 86_400.0);
        let start = ((lo + hi - len) / 2.0).clamp(0.0, 86_400.0 - len);
        self.view = (start, len);
    }

    /// Timeline rows for the given cameras (key, name). Click or drag to seek; the wheel
    /// or a pinch zooms around the pointer, and scrolling sideways moves along.
    pub fn timeline(&mut self, ui: &mut egui::Ui, rows: &[(ChannelKey, String)]) {
        let Some(day) = self.day else { return };
        self.fit_view(rows, day);
        let (recs, events) = {
            let s = self.shared.lock().unwrap();
            (
                s.recordings.get(&day).cloned().unwrap_or_default(),
                s.events.get(&day).cloned().unwrap_or_default(),
            )
        };
        let label_w = 110.0;
        let row_h = 16.0;
        let axis_h = 18.0;
        let height = axis_h + row_h * rows.len().max(1) as f32 + 4.0;
        let (outer, resp) =
            ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click_and_drag());
        let bar = Rect::from_min_max(pos2(outer.min.x + label_w, outer.min.y), outer.max);
        let (v0, vlen) = self.view;
        let x_of = |secs_in_day: f32| bar.min.x + (secs_in_day - v0) / vlen * bar.width();
        let t_of = |x: f32| v0 + (x - bar.min.x) / bar.width() * vlen;
        let p = ui.painter_at(outer);
        p.rect_filled(bar, 2.0, Color32::from_gray(22));

        // Hour ticks, thinned out to fit.
        let step = [300.0, 900.0, 1800.0, 3600.0, 7200.0, 10_800.0]
            .into_iter()
            .find(|s| bar.width() / (vlen / s) >= 46.0)
            .unwrap_or(21_600.0);
        let mut t = (v0 / step).ceil() * step;
        while t <= v0 + vlen {
            let x = x_of(t);
            p.line_segment(
                [pos2(x, bar.min.y + axis_h - 4.0), pos2(x, bar.max.y)],
                Stroke::new(1.0, Color32::from_gray(40)),
            );
            let s = t as i64;
            p.text(
                pos2(x + 3.0, bar.min.y + 2.0),
                Align2::LEFT_TOP,
                format!("{:02}:{:02}", s / 3600, s / 60 % 60),
                FontId::proportional(11.0),
                Color32::from_gray(150),
            );
            t += step;
        }

        for (i, (key, name)) in rows.iter().enumerate() {
            let y = bar.min.y + axis_h + row_h * i as f32;
            p.text(
                pos2(outer.min.x + 4.0, y + row_h / 2.0),
                Align2::LEFT_CENTER,
                name,
                FontId::proportional(12.0),
                Color32::from_gray(200),
            );
            for r in recs.get(key).into_iter().flatten() {
                let a = (from_xml(&r.start) - day.start()) as f32;
                let b = (from_xml(&r.end) - day.start()) as f32;
                if b < v0 || a > v0 + vlen {
                    continue;
                }
                let rect = Rect::from_min_max(
                    pos2(x_of(a).max(bar.min.x), y + 2.0),
                    pos2(x_of(b).min(bar.max.x).max(x_of(a) + 2.0), y + row_h - 2.0),
                );
                // Continuous recording is the background; events stand out on top.
                p.rect_filled(
                    rect,
                    1.0,
                    record_color(&r.record_types).gamma_multiply(0.45),
                );
            }
        }

        // Events (as in the list), most important kinds drawn last (on top).
        let items = list_items(rows, (&events, &recs), &self.show);
        self.follow_event(&items);
        let mut hits: Vec<(Rect, &Item)> = Vec::new();
        // Each with its row and where the next one on that row starts.
        let mut drawn: Vec<(usize, Option<i64>, &Item)> = Vec::new();
        for (row, (key, _)) in rows.iter().enumerate() {
            let (mut next, mut last) = (None, None);
            for it in items.iter().filter(|i| i.key == *key) {
                // Newest first. Several can start at once.
                if last.is_some_and(|l| l > it.start) {
                    next = last;
                }
                last = Some(it.start);
                drawn.push((row, next, it));
            }
        }
        drawn.sort_by_key(|(_, _, i)| i.rank());
        for (row, next, it) in drawn {
            let y = bar.min.y + axis_h + row_h * row as f32;
            let a = (it.start - day.start()) as f32;
            let b = (it.end - day.start()) as f32;
            if b < v0 || a > v0 + vlen {
                continue;
            }
            let next = next.map(|n| x_of((n - day.start()) as f32));
            let (x0, x1) = mark_span(x_of(a), x_of(b), next);
            let r = Rect::from_min_max(
                pos2(x0.max(bar.min.x), y + 1.0),
                pos2(x1.min(bar.max.x), y + row_h - 1.0),
            );
            p.rect_filled(r, 1.0, it.color());
            if self.is_selected(it) {
                p.rect_stroke(
                    r.expand(1.5),
                    2.0,
                    Stroke::new(1.5, Color32::WHITE),
                    StrokeKind::Outside,
                );
            }
            hits.push((r, it));
        }
        // The event under the pointer, and whether a click there plays it from its start.
        let hit_at = |pt: egui::Pos2| {
            let (r, it) = &hits[mark_at(hits.iter().map(|(r, _)| *r), pt)?];
            Some(((*it).clone(), means_start(*r, pt.x)))
        };
        // The camera row at a height (none on the hours above, or below the last).
        let row_at = |y: f32| {
            let i = (y - bar.min.y - axis_h) / row_h;
            (i >= 0.0 && (i as usize) < rows.len()).then_some(i as usize)
        };
        let hovered_event = resp.hover_pos().and_then(hit_at);
        let clicked_event = resp
            .clicked()
            .then(|| resp.interact_pointer_pos().and_then(hit_at))
            .flatten();

        // The clip marks: a band between them, a line for each.
        let mark_x = |t: i64| x_of((t - day.start()) as f32);
        let band = match self.marks {
            [Some(a), Some(b)] => Some((mark_x(a), mark_x(b))),
            _ => None,
        };
        if let Some((x0, x1)) = band {
            let r = Rect::from_min_max(
                pos2(x0.max(bar.min.x), bar.min.y + axis_h - 4.0),
                pos2(x1.min(bar.max.x), bar.max.y),
            );
            if r.width() > 0.0 {
                p.rect_filled(r, 0.0, ACCENT.gamma_multiply(0.18));
            }
        }
        for t in self.marks.into_iter().flatten() {
            let x = mark_x(t);
            if (bar.min.x..=bar.max.x).contains(&x) {
                p.line_segment(
                    [pos2(x, bar.min.y + axis_h - 4.0), pos2(x, bar.max.y)],
                    Stroke::new(1.5, ACCENT),
                );
            }
        }

        // Playhead.
        let pos = (self.position() - day.start()) as f32;
        if (v0..=v0 + vlen).contains(&pos) {
            let x = x_of(pos);
            p.line_segment(
                [pos2(x, bar.min.y), pos2(x, bar.max.y)],
                Stroke::new(2.0, Color32::from_rgb(255, 210, 80)),
            );
        }

        // Hover readout, click/drag to seek, wheel to zoom.
        if let Some(hp) = resp.hover_pos()
            && bar.contains(hp)
        {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            let t = t_of(hp.x).clamp(0.0, 86_399.0);
            p.line_segment(
                [pos2(hp.x, bar.min.y), pos2(hp.x, bar.max.y)],
                Stroke::new(1.0, Color32::from_white_alpha(70)),
            );
            // Without footage at that time, show what a click would play instead.
            let mut text = hms(t as i64);
            if let Some((it, true)) = &hovered_event {
                text = format!("{text} → {}", hms(it.start));
            } else {
                let aim = self.aim_at(rows, row_at(hp.y), day.start() + t as i64);
                if let Some((key, (a, b))) = &aim.instead
                    && let Some(row) = rows.iter().position(|(k, _)| k == key)
                {
                    text = format!("{text} → {}", hms(aim.at));
                    let y = bar.min.y + axis_h + row_h * row as f32;
                    let x = |t: i64| x_of((t - day.start()) as f32).clamp(bar.min.x, bar.max.x);
                    let r = Rect::from_min_max(pos2(x(*a), y + 1.0), pos2(x(*b), y + row_h - 1.0));
                    p.rect_stroke(
                        r.expand(1.5),
                        2.0,
                        Stroke::new(1.5, Color32::from_white_alpha(170)),
                        StrokeKind::Outside,
                    );
                }
            }
            // Left of the pointer when there is no room on its right.
            let (x, align) = if hp.x + 130.0 > bar.max.x {
                (hp.x - 4.0, Align2::RIGHT_BOTTOM)
            } else {
                (hp.x + 4.0, Align2::LEFT_BOTTOM)
            };
            p.text(
                pos2(x, bar.max.y - 2.0),
                align,
                text,
                FontId::monospace(11.0),
                Color32::WHITE,
            );
            let (scroll, pinch) = ui.input(|i| (i.smooth_scroll_delta, i.zoom_delta()));
            // A trackpad reports a bit of both directions: the larger one is meant.
            if scroll.x.abs() > scroll.y.abs() {
                self.pan(-scroll.x / bar.width());
            } else if scroll.y != 0.0 {
                self.zoom_around((-scroll.y / 200.0).exp(), t);
            }
            if pinch != 1.0 {
                self.zoom_around(1.0 / pinch, t);
            }
        }
        if let Some((it, from_start)) = &hovered_event {
            resp.clone().on_hover_text_at_pointer(format!(
                "{} · {} · {}–{}\nClick to play from {}{}",
                it.label(),
                it.camera,
                hms(it.start),
                hms(it.end),
                if *from_start { "the start" } else { "here" },
                if rows.len() > 1 {
                    "\nDouble-click to watch this camera alone"
                } else {
                    ""
                }
            ));
        }
        if rows.len() > 1
            && resp.double_clicked()
            && let Some((it, _)) = &clicked_event
        {
            // (Its first click already plays it.)
            self.focus_request = Some(it.key.clone());
        } else if let Some((it, true)) = clicked_event {
            self.fit = false;
            self.select(&it);
        } else if (resp.clicked() || resp.drag_stopped())
            && let Some(pp) = resp.interact_pointer_pos()
            && pp.x >= bar.min.x
        {
            self.selected = None;
            let t = t_of(pp.x).clamp(0.0, 86_399.0) as i64;
            self.pick_time(rows, row_at(pp.y), day.start() + t);
        }
        if self.is_seeking() || self.pending_day.is_some() {
            p.rect_filled(bar, 2.0, Color32::from_black_alpha(120));
            let text = if self.pending_seek.is_some() {
                "Loading… (your last click is next)"
            } else {
                "Loading…"
            };
            p.text(
                bar.center(),
                Align2::CENTER_CENTER,
                text,
                FontId::proportional(13.0),
                Color32::WHITE,
            );
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(200));
        }
        p.rect_stroke(
            bar,
            2.0,
            Stroke::new(1.0, Color32::from_gray(50)),
            StrokeKind::Inside,
        );
    }
}

const ACCENT: Color32 = Color32::from_rgb(64, 156, 255);

pub(crate) const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// "12 s", "3 min 5 s", "1 h 2 min"
fn duration(secs: i64) -> String {
    match secs {
        s if s < 60 => format!("{s} s"),
        s if s < 3600 => match s % 60 {
            0 => format!("{} min", s / 60),
            r => format!("{} min {r} s", s / 60),
        },
        s => format!("{} h {} min", s / 3600, s / 60 % 60),
    }
}

/// A scheduled recording for [`Playback::seed_demo`]: the blue bar events sit on.
fn demo_recording(start: i64, end: i64) -> Recording {
    Recording {
        name: "demo".into(),
        start: to_xml(start),
        end: to_xml(end),
        size: 0,
        record_types: vec!["sched".into()],
        has_audio: false,
        stream: bc::bc_protocol::StreamKind::Sub,
    }
}

/// One of a camera that records only events.
fn demo_clip(start: i64, end: i64, why: &str) -> Recording {
    Recording {
        record_types: vec![why.into()],
        ..demo_recording(start, end)
    }
}

/// Timeline colour for a recording, by its most interesting trigger.
fn record_color(types: &[String]) -> Color32 {
    let has = |t: &str| types.iter().any(|x| x == t);
    if has("people") || has("face") {
        Color32::from_rgb(230, 90, 80)
    } else if has("vehicle") || has("nonmotorveh") {
        Color32::from_rgb(200, 120, 230)
    } else if has("dog_cat") || has("package") || has("visitor") {
        Color32::from_rgb(240, 170, 60)
    } else if has("md") || has("io") {
        Color32::from_rgb(240, 200, 70)
    } else {
        Color32::from_rgb(70, 140, 220)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle_playback() -> (tokio::runtime::Runtime, Playback) {
        let rt = tokio::runtime::Runtime::new().unwrap();
        // No cameras: nothing connects.
        let pb = Playback::new(&vec![], rt.handle(), Arc::new(|| {}));
        (rt, pb)
    }

    #[test]
    fn a_scripted_day_survives_the_lookup_pass() {
        let (rt, mut pb) = idle_playback();
        let keys = ["cam-a".to_string(), "cam-b".to_string()];
        pb.seed_demo(&keys, false);
        assert!(pb.ready());
        let day = pb.day.expect("seeded day");
        let pos = pb.position();
        assert!(
            (day.start()..day.start() + 86_400).contains(&pos),
            "playhead {pos} left {day:?}"
        );
        // The empty camera list is what `--file` playback has: the lookup must not
        // wipe the scripted day or report that nothing was recorded.
        let repaint: pipeline::Repaint = Arc::new(|| {});
        pb.update(&Vec::new(), rt.handle(), &repaint);
        assert!(pb.notice.is_none());
        assert!(!pb.busy());
        let rows: Vec<_> = keys.iter().map(|k| (k.clone(), k.clone())).collect();
        assert!(pb.items(&rows).len() >= 2);
    }

    /// A playback on the scripted day (footage all of today and yesterday), with today
    /// and yesterday.
    fn scripted_playback() -> (tokio::runtime::Runtime, Playback, Day, Day) {
        let (rt, mut pb) = idle_playback();
        pb.seed_demo(&["cam-a".to_string()], false);
        let today = pb.day.expect("seeded day");
        (rt, pb, today, today.add_days(-1))
    }

    /// Mark `day`'s list as still being fetched, or as arrived.
    fn set_loading(pb: &Playback, day: Day, loading: bool) {
        let tag = format!("day {day:?}");
        let mut s = pb.shared.lock().unwrap();
        if loading {
            s.loading.insert(tag);
        } else {
            s.loading.remove(&tag);
        }
    }

    #[test]
    fn a_picked_day_plays_from_its_first_recording_once_listed() {
        let (rt, mut pb, _, yesterday) = scripted_playback();
        let repaint: pipeline::Repaint = Arc::new(|| {});
        let before = pb.playhead;
        set_loading(&pb, yesterday, true);
        pb.pick_day(yesterday);
        pb.update(&Vec::new(), rt.handle(), &repaint);
        assert_eq!(pb.day, Some(yesterday), "the day shows at once");
        assert_eq!(pb.playhead, before, "playback waits for the list");
        set_loading(&pb, yesterday, false);
        pb.update(&Vec::new(), rt.handle(), &repaint);
        assert_eq!(pb.playhead, yesterday.start());
    }

    #[test]
    fn a_seek_made_while_a_picked_day_loads_is_not_undone() {
        let (rt, mut pb, _, yesterday) = scripted_playback();
        let repaint: pipeline::Repaint = Arc::new(|| {});
        set_loading(&pb, yesterday, true);
        pb.pick_day(yesterday);
        // A click on the timeline at 14:00 before the day's list has arrived.
        let clicked = yesterday.start() + 14 * 3600;
        pb.seek(clicked);
        pb.update(&Vec::new(), rt.handle(), &repaint);
        // The list arrives: playback stays at the click, not back at 00:00.
        set_loading(&pb, yesterday, false);
        pb.update(&Vec::new(), rt.handle(), &repaint);
        assert_eq!(pb.playhead, clicked);
        assert_eq!(pb.position(), clicked);
        assert_eq!(pb.day, Some(yesterday));
    }

    #[test]
    fn the_timeline_follows_playback_past_midnight() {
        let (_rt, mut pb, today, yesterday) = scripted_playback();
        pb.seek(yesterday.start() + 86_390);
        pb.report_position(Some(yesterday.start() + 86_395), true);
        assert_eq!(pb.day, Some(yesterday));
        pb.report_position(Some(today.start() + 2), true);
        assert_eq!(pb.day, Some(today));
        assert_eq!(pb.month, Some(today.first_of_month()));
        // The (zoomed) timeline shows the playhead again.
        let (start, len) = pb.view;
        assert!((start..=start + len).contains(&2.0), "view {:?}", pb.view);
    }

    #[test]
    fn a_key_frame_from_before_midnight_does_not_flip_the_day_back() {
        let (_rt, mut pb, today, yesterday) = scripted_playback();
        // A seek to the very start of today: the tile first says 00:00:00, then its
        // first picture is the key frame 2 s earlier, on yesterday.
        pb.seek(today.start());
        pb.report_position(Some(today.start()), true);
        pb.report_position(Some(today.start() - 2), true);
        assert_eq!(pb.day, Some(today), "the day asked for stays");
        assert_ne!(pb.day, Some(yesterday));
        pb.report_position(Some(today.start() + 1), true);
        assert_eq!(pb.day, Some(today));
    }

    #[test]
    fn a_day_picked_in_the_calendar_stays_while_playback_passes_midnight() {
        let (_rt, mut pb, today, yesterday) = scripted_playback();
        pb.seek(yesterday.start() + 86_390);
        pb.report_position(Some(yesterday.start() + 86_395), true);
        let picked = today.add_days(-5);
        set_loading(&pb, picked, true);
        pb.pick_day(picked);
        pb.report_position(Some(today.start() + 2), true);
        assert_eq!(pb.day, Some(picked));
    }

    #[test]
    fn a_camera_with_its_next_footage_a_day_later_does_not_take_the_timeline_there() {
        let (_rt, mut pb, today, yesterday) = scripted_playback();
        let asked = yesterday.start() + 86_390;
        pb.seek(asked);
        // The first camera has nothing until after midnight; the other is still loading.
        pb.report_position(Some(today.start() + 5), false);
        assert_eq!((pb.day, pb.position()), (Some(yesterday), asked));
        pb.report_position(Some(asked), true);
        assert_eq!(pb.day, Some(yesterday));
        // Once that is what plays, the timeline goes along.
        pb.report_position(Some(today.start() + 5), true);
        assert_eq!(pb.day, Some(today));
    }

    #[test]
    fn a_picked_day_is_kept_from_an_earlier_click_and_a_30_second_skip() {
        let (rt, mut pb, today, yesterday) = scripted_playback();
        let repaint: pipeline::Repaint = Arc::new(|| {});
        // Two clicks on today, the second one queued; then a day is picked.
        pb.seek(today.start() + 60);
        pb.seek(today.start() + 120);
        assert!(pb.pending_seek.is_some());
        set_loading(&pb, yesterday, true);
        pb.pick_day(yesterday);
        pb.settle(true);
        assert_eq!(pb.day, Some(yesterday), "the queued click is dropped");
        pb.skip(30);
        assert_eq!(pb.day, Some(yesterday), "a skip waits for the day");
        set_loading(&pb, yesterday, false);
        pb.update(&Vec::new(), rt.handle(), &repaint);
        assert_eq!(pb.playhead, yesterday.start());
    }

    #[test]
    fn stepping_passes_two_kinds_that_start_together() {
        let (_rt, mut pb) = idle_playback();
        let key = "cam-a".to_string();
        pb.seed_demo(std::slice::from_ref(&key), false);
        let day = pb.day.unwrap();
        let at = |t: i64, kind| Event {
            start: day.start() + t,
            end: day.start() + t + 10,
            kind,
        };
        let events = vec![
            at(600, Kind::Motion),
            at(1_200, Kind::Person),
            at(1_200, Kind::Vehicle),
            at(1_800, Kind::Motion),
        ];
        let found = HashMap::from([(key.clone(), events)]);
        pb.shared.lock().unwrap().events.insert(day, found);
        let rows = vec![(key.clone(), key)];
        let items = pb.items(&rows);
        assert_eq!(items[1].start, items[2].start);
        pb.select(&items[0]);
        // The two are a Moment: from outside it begins with its first event.
        for (later, want) in [(false, &[2, 3][..]), (true, &[2, 1, 0])] {
            for &i in want {
                pb.step_event(&rows, later);
                assert_eq!(pb.selected_row(&items), Some(i), "later: {later}");
            }
        }
        // Without its reel each of them is stepped to, the other way too.
        pb.select(&items[1]);
        for i in [2, 3] {
            pb.step_event(&rows, false);
            assert_eq!(pb.selected_row(&items), Some(i));
        }
    }

    #[test]
    fn a_row_on_screen_is_not_moved_by_picking_it() {
        let (_rt, mut pb) = idle_playback();
        pb.seed_demo(&["cam-a".to_string()], false);
        let day = pb.day.unwrap();
        let events = (0..200)
            .map(|i| Event {
                start: day.start() + i * 60,
                end: day.start() + i * 60 + 10,
                kind: Kind::Motion,
            })
            .collect();
        let key = "cam-a".to_string();
        pb.shared
            .lock()
            .unwrap()
            .events
            .insert(day, HashMap::from([(key.clone(), events)]));
        let rows = vec![(key.clone(), key)];
        let items = pb.items(&rows);
        let ctx = egui::Context::default();
        let draw = |pb: &mut Playback| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(300.0, 600.0))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| pb.event_list(ui, &rows));
            out.textures_delta.clear();
            pb.list_view.0
        };
        draw(&mut pb);
        // Far down: scrolled to, as it can't be seen.
        pb.select(&items[100]);
        let offset = draw(&mut pb);
        assert!(offset > 1_000.0, "{offset}");
        // Its neighbours are on screen: the list stays.
        for i in [103, 98] {
            pb.select(&items[i]);
            assert_eq!(draw(&mut pb), offset, "row {i}");
        }
    }

    #[test]
    fn a_clip_over_an_hour_is_refused_with_a_notice() {
        let (_rt, mut pb) = idle_playback();
        // An event of an hour, plus 5 s either side.
        pb.request_clip(Some("k".into()), 1_000 - 5, 1_000 + 3600 + 5);
        assert!(pb.clip_request.is_none());
        assert!(pb.notice.as_deref().is_some_and(|n| n.contains("an hour")));
        pb.request_clip(Some("k".into()), 1_000, 1_060);
        assert_eq!(pb.clip_request, Some((Some("k".into()), 1_000, 1_060)));
    }

    /// 15:00 on a day, and clips around it as a camera that records events only has them.
    const THREE: i64 = 20_000 * 86_400 + 15 * 3600;
    const CLIPS: [(i64, i64); 3] = [
        (THREE - 1_800, THREE - 1_780),
        (THREE - 60, THREE - 30),
        (THREE + 480, THREE + 504),
    ];

    fn clips_of(key: &str, clips: &[(i64, i64)]) -> (ChannelKey, Vec<(i64, i64)>) {
        (key.to_string(), clips.to_vec())
    }

    #[test]
    fn a_pick_between_clips_plays_the_nearest_one() {
        let cam = [clips_of("a", &CLIPS)];
        let at = |t: i64| aim(&cam, t).at;
        // Before the first, and after the last.
        assert_eq!(at(THREE - 9_000), CLIPS[0].0);
        assert_eq!(at(THREE + 9_000), CLIPS[2].0);
        // Inside a clip: exactly there.
        assert_eq!(
            aim(&cam, THREE - 40),
            Aim {
                at: THREE - 40,
                instead: None
            }
        );
        // 15:00 is half a minute after one clip and 8 minutes before the next (it played
        // the next); 15:05 is nearer the next.
        assert_eq!(at(THREE), CLIPS[1].0);
        assert_eq!(at(THREE + 300), CLIPS[2].0);
        // The very end of a clip counts as that clip: the device would go on to the next.
        assert_eq!(at(CLIPS[1].1), CLIPS[1].0);
        // Nothing listed: the time as picked.
        assert_eq!(
            aim(&[], THREE),
            Aim {
                at: THREE,
                instead: None
            }
        );
    }

    #[test]
    fn a_pick_just_after_long_footage_plays_its_end() {
        let cam = [clips_of("a", &[(THREE - 7_200, THREE)])];
        assert_eq!(aim(&cam, THREE + 20).at, THREE - 30);
        assert_eq!(aim(&cam, THREE - 9_000).at, THREE - 7_200);
    }

    #[test]
    fn recordings_that_follow_on_are_one_stretch() {
        let recs = [
            rec("b", THREE + 3_601, THREE + 7_200),
            rec("a", THREE, THREE + 3_600),
            rec("c", THREE + 7_300, THREE + 7_320),
        ];
        assert_eq!(
            stretches(&recs),
            [(THREE, THREE + 7_200), (THREE + 7_300, THREE + 7_320)]
        );
    }

    /// A playback listing `CLIPS` for cam-a, one long recording for cam-b and nothing for
    /// cam-c, with their rows.
    fn mixed_playback() -> (tokio::runtime::Runtime, Playback, Vec<(ChannelKey, String)>) {
        let (rt, mut pb) = idle_playback();
        let day = Day::from_local(THREE);
        pb.day = Some(day);
        let clips = CLIPS.iter().map(|&(a, b)| rec("x", a, b)).collect();
        let long = vec![rec("y", day.start(), day.start() + 86_399)];
        pb.shared.lock().unwrap().recordings.insert(
            day,
            HashMap::from([
                ("cam-a".to_string(), clips),
                ("cam-b".to_string(), long),
                ("cam-c".to_string(), vec![]),
            ]),
        );
        let rows = ["cam-a", "cam-b", "cam-c"]
            .map(|k| (k.to_string(), k.to_string()))
            .to_vec();
        (rt, pb, rows)
    }

    #[test]
    fn a_pick_goes_by_the_camera_whose_row_it_is_on() {
        let (_rt, mut pb, rows) = mixed_playback();
        // On the event-only camera's row: its nearest clip, and the marker is there at
        // once and follows that camera.
        pb.pick_time(&rows, Some(0), THREE);
        assert_eq!(pb.position(), CLIPS[1].0);
        assert_eq!(pb.follow.as_deref(), Some("cam-a"));
        // On the continuous one's: the time itself.
        pb.seeking = None;
        pb.pick_time(&rows, Some(1), THREE);
        assert_eq!(pb.position(), THREE);
        assert_eq!(pb.follow.as_deref(), Some("cam-b"));
        // A camera without footage, or no row: any camera's will do.
        for row in [Some(2), None] {
            pb.seeking = None;
            pb.pick_time(&rows, row, THREE + 100);
            assert_eq!(pb.position(), THREE + 100);
        }
    }

    #[test]
    fn an_event_does_not_start_in_the_clip_before() {
        let (_rt, mut pb, _) = mixed_playback();
        let item = |start| Item {
            key: "cam-a".into(),
            camera: "cam-a".into(),
            start,
            end: start + 5,
            kinds: vec![Kind::Motion],
        };
        // It starts with its clip: not two seconds earlier.
        pb.select(&item(CLIPS[2].0));
        assert_eq!(pb.position(), CLIPS[2].0);
        pb.seeking = None;
        // Well into it: two seconds earlier, as before.
        pb.select(&item(CLIPS[2].0 + 10));
        assert_eq!(pb.position(), CLIPS[2].0 + 8);
        assert_eq!(pb.follow.as_deref(), Some("cam-a"));
    }

    #[test]
    fn the_nearest_of_several_thin_marks_is_picked() {
        let mark = |x: f32| Rect::from_min_max(pos2(x, 10.0), pos2(x + 2.0, 24.0));
        let marks = [mark(100.0), mark(105.0), mark(300.0)];
        let at = |x: f32, y: f32| mark_at(marks, pos2(x, y));
        // Between the first two, within reach of both: the last drawn always won.
        assert_eq!(at(103.0, 15.0), Some(0));
        assert_eq!(at(104.5, 15.0), Some(1));
        assert_eq!(at(302.9, 15.0), Some(2));
        assert_eq!(at(310.0, 15.0), None);
        assert_eq!(at(101.0, 40.0), None, "another camera's row");
        // Two kinds on the same spot: the one on top.
        assert_eq!(mark_at([mark(50.0), mark(50.0)], pos2(51.0, 15.0)), Some(1));
    }

    fn rec(name: &str, start: i64, end: i64) -> Recording {
        Recording {
            name: name.into(),
            start: to_xml(start),
            end: to_xml(end),
            size: 0,
            record_types: Vec::new(),
            has_audio: false,
            stream: bc::bc_protocol::StreamKind::Main,
        }
    }

    #[test]
    fn device_recordings_move_onto_the_display_day() {
        // Display in UTC-8, the device's calendar in UTC: device = display + 8 h.
        let shift = 8 * 3600;
        let day = Day::from_local(crate::clock::days_from_civil(2026, 12, 1) * 86_400);
        let dev = |d: u8, h: i64| crate::clock::days_from_civil(2026, 12, d) * 86_400 + h * 3600;
        let recs = vec![
            // Device Dec 1 03:00–04:00 = display Nov 30 19:00–20:00: not this day.
            rec("a", dev(1, 3), dev(1, 4)),
            // Device Dec 1 07:00–09:00 = display Nov 30 23:00 – Dec 1 01:00: across midnight.
            rec("b", dev(1, 7), dev(1, 9)),
            // Device Dec 2 01:00–02:00 = display Dec 1 17:00–18:00 (the device's next day).
            rec("c", dev(2, 1), dev(2, 2)),
            // The same recording listed by both device days' searches.
            rec("c", dev(2, 1), dev(2, 2)),
        ];
        let out = to_display_recordings(recs, shift, day);
        let got: Vec<(&str, i64, i64)> = out
            .iter()
            .map(|r| (r.name.as_str(), from_xml(&r.start), from_xml(&r.end)))
            .collect();
        let disp = |d: u8, h: i64| crate::clock::days_from_civil(2026, 12, d) * 86_400 + h * 3600;
        assert_eq!(
            got,
            [
                ("b", disp(1, -1), disp(1, 1)),
                ("c", disp(1, 17), disp(1, 18)),
            ]
        );
    }

    #[test]
    fn device_month_days_move_onto_the_display_days() {
        let month = Day {
            year: 2026,
            month: 12,
            day: 1,
        };
        let jan = month.add_months(1);
        let nov = month.add_months(-1);
        // Display in UTC-8, the device's calendar in UTC: device = display + 8 h.
        let ahead = 8 * 3600;
        assert_eq!(device_months(month, ahead), [month, jan]);
        // Device Dec 2 is display Dec 1 16:00 – Dec 2 15:59: both days get a dot.
        assert_eq!(
            to_display_days(month, month, &[2], ahead),
            BTreeSet::from([1, 2])
        );
        // Device Jan 1 starts on display Dec 31; Jan's part isn't this month.
        assert_eq!(
            to_display_days(month, jan, &[1], ahead),
            BTreeSet::from([31])
        );
        // A device behind the display: device Nov 30 ends on display Dec 1 07:59.
        let behind = -8 * 3600;
        assert_eq!(device_months(month, behind), [nov, month]);
        assert_eq!(
            to_display_days(month, nov, &[30], behind),
            BTreeSet::from([1])
        );
        // No shift: days map one to one, and nonsense day numbers are dropped.
        assert_eq!(device_months(month, 0), [month]);
        assert_eq!(
            to_display_days(month, month, &[0, 5, 32], 0),
            BTreeSet::from([5])
        );
    }

    #[test]
    fn todays_event_list_does_not_lock_twice() {
        let (_rt, mut pb) = idle_playback();
        pb.shared.lock().unwrap().offset = Some(0);
        pb.day = pb.today();
        assert_eq!(pb.list_days().len(), 2, "today covers yesterday too");
        // On another thread, so a deadlock fails the test instead of hanging it.
        let (tx, rx) = std::sync::mpsc::channel();
        let pb = Arc::new(pb);
        let p = pb.clone();
        std::thread::spawn(move || {
            let _ = tx.send(p.items(&[]).len());
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)),
            Ok(0),
            "items() deadlocked"
        );
    }

    #[test]
    fn position_holds_while_a_seek_loads_and_follows_the_tiles() {
        let (_rt, mut pb) = idle_playback();
        pb.seek_now(1_000);
        assert_eq!(pb.position(), 1_000, "nothing plays until video arrives");
        pb.settle(true);
        pb.report_position(Some(1_004), true);
        assert_eq!(pb.position(), 1_004);
        // A frame where no tile reports continues from the last report, not from the
        // seek (which would count any stall as played time).
        pb.report_position(None, true);
        assert_eq!(pb.position(), 1_004);
    }

    #[test]
    fn a_seek_that_times_out_without_video_does_not_run_on() {
        let (_rt, mut pb) = idle_playback();
        pb.seek_now(2_000);
        pb.seeking = Some(Instant::now() - std::time::Duration::from_secs(9));
        let before = pb.started;
        pb.settle(false);
        assert!(pb.seeking.is_none());
        assert_eq!(
            pb.started, before,
            "the clock only restarts when video arrives"
        );
    }

    #[test]
    fn the_list_scrolls_to_the_event_nearest_a_picked_time() {
        let at = |start, end| Item {
            key: "192.0.2.10:9000/ch1".into(),
            camera: "Camera".into(),
            kinds: vec![Kind::Motion],
            start,
            end,
        };
        // Newest first, as the list shows them.
        let items = [at(9_000, 9_060), at(5_000, 5_010), at(1_000, 1_100)];
        assert_eq!(nearest(&items, 5_005), Some(1), "inside an event");
        assert_eq!(
            nearest(&items, 6_000),
            Some(1),
            "after one, long before the next"
        );
        assert_eq!(nearest(&items, 8_900), Some(0), "just before one");
        assert_eq!(nearest(&items, 20), Some(2), "before the first of the day");
        assert_eq!(
            nearest(&items, 3_050),
            Some(1),
            "a tie goes to the later event"
        );
        assert_eq!(nearest(&[], 5_000), None);
    }

    #[test]
    fn a_seek_asks_the_list_to_scroll_to_that_time() {
        let (_rt, mut pb) = idle_playback();
        pb.seek(5_000);
        assert_eq!(pb.scroll_near, Some(5_000));
    }

    #[test]
    fn zooming_keeps_the_time_under_the_pointer() {
        let (_rt, mut pb) = idle_playback();
        pb.view = (40_000.0, 20_000.0);
        // The pointer is a quarter along, which is 45_000, through many small steps.
        for _ in 0..40 {
            let (start, len) = pb.view;
            pb.zoom_around(0.95, start + len * 0.25);
        }
        let (start, len) = pb.view;
        assert!(len < 3_000.0);
        assert!((start + len * 0.25 - 45_000.0).abs() < 5.0, "{start} {len}");
        // Never past the ends of the day.
        pb.zoom_around(1_000.0, 45_000.0);
        assert_eq!(pb.view, (0.0, 86_400.0));
    }

    #[test]
    fn the_zoom_buttons_stay_with_what_is_on_screen() {
        let (_rt, mut pb) = idle_playback();
        // The playhead is out of view: the middle stays the middle.
        pb.view = (40_000.0, 8_000.0);
        pb.zoom_button(0.5, 70_000.0);
        assert_eq!(pb.view, (42_000.0, 4_000.0));
        // In view: it stays where it is, a quarter along.
        pb.zoom_button(0.5, 43_000.0);
        assert_eq!(pb.view, (42_500.0, 2_000.0));
        pb.zoom_button(2.0, 43_000.0);
        assert_eq!(pb.view, (42_000.0, 4_000.0));
        // Sideways, and not past the ends of the day.
        pb.pan(0.5);
        assert_eq!(pb.view, (44_000.0, 4_000.0));
        pb.pan(-100.0);
        assert_eq!(pb.view.0, 0.0);
    }

    #[test]
    fn a_click_inside_a_wide_mark_means_that_time() {
        let mark = |w: f32| Rect::from_min_max(pos2(100.0, 10.0), pos2(100.0 + w, 20.0));
        // Too narrow to aim: anywhere on it, or just beside it, is the event.
        for x in [98.0, 100.0, 111.0, 122.0] {
            assert!(means_start(mark(20.0), x), "{x}");
        }
        assert!(means_start(mark(60.0), 98.0) && means_start(mark(60.0), 105.0));
        assert!(!means_start(mark(60.0), 110.0) && !means_start(mark(60.0), 159.0));
    }

    #[test]
    fn the_list_scrolls_once_its_events_have_loaded() {
        let (_rt, mut pb) = idle_playback();
        let job = "loading".to_string();
        pb.shared.lock().unwrap().loading.insert(job.clone());
        pb.seek(5_000);
        assert_eq!(pb.take_scroll(false), Some(5_000));
        assert_eq!(pb.take_scroll(false), Some(5_000), "still loading");
        pb.shared.lock().unwrap().loading.clear();
        assert_eq!(pb.take_scroll(false), Some(5_000));
        assert_eq!(pb.take_scroll(false), None, "only once");
        // The user's own scrolling ends it.
        pb.shared.lock().unwrap().loading.insert(job);
        pb.seek(6_000);
        assert_eq!(pb.take_scroll(true), None);
        assert_eq!(pb.take_scroll(false), None);
    }

    #[test]
    fn a_30_second_skip_leaves_the_list_where_it_is() {
        let (_rt, mut pb) = idle_playback();
        pb.seek(5_000);
        pb.take_scroll(false);
        pb.seeking = None;
        pb.skip(30);
        assert!((5_030..5_033).contains(&pb.playhead), "{}", pb.playhead);
        assert_eq!(pb.take_scroll(false), None);
    }

    #[test]
    fn a_picked_event_selects_its_camera_and_keeps_the_grid() {
        let (_rt, mut pb) = idle_playback();
        pb.select(&Item {
            key: "192.0.2.10:9000/ch3".into(),
            camera: "Camera".into(),
            kinds: vec![Kind::Person],
            start: 5_000,
            end: 5_010,
        });
        assert_eq!(
            pb.select_request.take().as_deref(),
            Some("192.0.2.10:9000/ch3")
        );
        assert_eq!(pb.focus_request, None);
    }

    fn typed(start: i64, end: i64, why: &[&str]) -> Recording {
        Recording {
            record_types: why.iter().map(|w| (*w).to_string()).collect(),
            ..rec("x", start, end)
        }
    }

    #[test]
    fn each_clip_of_an_event_only_camera_is_one_row() {
        let recordings = HashMap::from([(
            "a".to_string(),
            vec![
                typed(1_000, 1_030, &["md", "people"]),
                typed(2_000, 2_020, &["md"]),
                // Nothing says why this one was recorded.
                typed(3_000, 3_015, &["other"]),
                // One clip in two files.
                typed(4_000, 4_060, &["vehicle"]),
                typed(4_061, 4_090, &["md"]),
            ],
        )]);
        let events = HashMap::from([(
            "a".to_string(),
            vec![
                ev(997, 1_010, Kind::Motion), // listed a moment before its clip
                ev(1_005, 1_012, Kind::Person),
                ev(1_020, 1_025, Kind::Person),
                ev(2_003, 2_010, Kind::Animal),
                ev(9_000, 9_010, Kind::Vehicle), // not recorded
            ],
        )]);
        let items = |show: &[bool; 4]| list_items(&rows(), (&events, &recordings), show);
        let summary = |items: &[Item]| -> Vec<(i64, i64, String)> {
            items.iter().map(|i| (i.start, i.end, i.label())).collect()
        };
        assert_eq!(
            summary(&items(&[true; 4])),
            [
                (9_000, 9_010, "Vehicle".to_string()),
                (4_000, 4_090, "Vehicle".to_string()),
                (3_000, 3_015, "Recording".to_string()),
                (2_000, 2_020, "Animal".to_string()),
                (1_000, 1_030, "Person".to_string()),
            ]
        );
        // A clip stays while any kind in it is shown.
        let mut show = [false; 4];
        show[Kind::Person.index()] = true;
        assert_eq!(items(&show).len(), 1);
        show[Kind::Motion.index()] = true;
        let starts: Vec<i64> = items(&show).iter().map(|i| i.start).collect();
        assert_eq!(starts, [4_000, 3_000, 2_000, 1_000]);
    }

    #[test]
    fn continuous_footage_lists_its_events_not_its_files() {
        let recordings = HashMap::from([(
            "a".to_string(),
            vec![
                typed(0, 3_600, &["sched"]),
                // A part marked as motion, between scheduled ones.
                typed(3_601, 3_700, &["md"]),
                typed(3_701, 7_200, &["sched", "md"]),
            ],
        )]);
        let events = HashMap::from([("a".to_string(), vec![ev(3_610, 3_620, Kind::Motion)])]);
        let items = list_items(&rows(), (&events, &recordings), &[true; 4]);
        assert_eq!(items.len(), 1);
        assert_eq!((items[0].start, items[0].end), (3_610, 3_620));
    }

    #[test]
    fn a_picked_event_without_footage_says_what_plays_instead() {
        let (_rt, mut pb, _) = mixed_playback();
        let item = |start: i64| Item {
            key: "cam-a".into(),
            camera: "cam-a".into(),
            start,
            end: start + 5,
            kinds: vec![Kind::Motion],
        };
        pb.select(&item(THREE));
        assert_eq!(pb.position(), CLIPS[1].0);
        assert!(pb.notice.as_deref().is_some_and(|n| n.contains("nearest")));
        // Listed a moment before its clip: that is its recording.
        pb.seeking = None;
        pb.select(&item(CLIPS[2].0 - 3));
        assert_eq!(pb.position(), CLIPS[2].0);
        assert_eq!(pb.notice, None);
    }

    #[test]
    fn the_selection_goes_along_when_playback_runs_into_the_next_clip() {
        let (_rt, mut pb, rows) = mixed_playback();
        // A past day: the list covers just that one.
        let items = pb.items(&rows[..1]);
        assert_eq!(items.len(), 3);
        pb.select(&items[1]);
        pb.settle(true);
        pb.report_position(Some(CLIPS[1].0 + 10), true);
        pb.follow_event(&items);
        assert!(pb.is_selected(&items[1]));
        // The gap skipped, into the last clip.
        pb.report_position(Some(CLIPS[2].0 + 1), true);
        pb.follow_event(&items);
        assert!(pb.is_selected(&items[0]));
        // So "earlier" goes back to the one before it.
        pb.step_event(&rows[..1], false);
        assert!(pb.is_selected(&items[1]));
    }

    #[test]
    fn rows_from_the_day_before_say_so() {
        let (_rt, mut pb) = idle_playback();
        let day = Day::from_local(THREE);
        pb.day = Some(day);
        assert_eq!(pb.list_time(THREE), "15:00:00");
        let before = Day::from_local(THREE - 86_400);
        let month = &MONTHS[before.month as usize - 1][..3];
        assert_eq!(
            pb.list_time(THREE - 86_400),
            format!("{} {month} 15:00:00", before.day)
        );
    }

    #[test]
    fn short_marks_are_widened_as_far_as_there_is_room() {
        assert_eq!(mark_span(100.0, 100.5, None), (100.0, 107.0));
        assert_eq!(mark_span(100.0, 140.0, None), (100.0, 140.0));
        assert_eq!(mark_span(100.0, 100.5, Some(105.0)), (100.0, 104.0));
        // Never invisible.
        assert_eq!(mark_span(100.0, 100.5, Some(101.0)), (100.0, 102.0));
    }

    #[test]
    fn the_timeline_opens_on_the_footage() {
        let (_rt, mut pb, rows) = mixed_playback();
        let day = Day::from_local(THREE);
        pb.playhead = THREE;
        pb.paused = true;
        // Still loading: the whole day, and later the footage.
        set_loading(&pb, day, true);
        pb.fit_view(&rows[..1], day);
        assert_eq!(pb.view, (0.0, 86_400.0));
        set_loading(&pb, day, false);
        pb.fit_view(&rows[..1], day);
        let (start, len) = pb.view;
        assert_eq!(len, 3_600.0, "not closer than an hour");
        let first = (CLIPS[0].0 - day.start()) as f32;
        let last = (CLIPS[2].1 - day.start()) as f32;
        assert!(start < first && start + len > last);
        // Once: then the view is the user's.
        pb.view = (0.0, 7_200.0);
        pb.fit_view(&rows[..1], day);
        assert_eq!(pb.view, (0.0, 7_200.0));
        // Continuous footage is the whole day.
        pb.fit = true;
        pb.fit_view(&rows, day);
        assert_eq!(pb.view, (0.0, 86_400.0));
        // Zoomed before the list had loaded: left alone.
        pb.fit = true;
        pb.zoom_around(0.5, 43_200.0);
        let view = pb.view;
        pb.fit_view(&rows[..1], day);
        assert_eq!(pb.view, view);
    }

    #[test]
    fn safe_start_defaults_to_five_minutes_ago() {
        assert_eq!(safe_start(10_000, &[]), 9_700);
        // Every camera has footage past that point.
        assert_eq!(safe_start(10_000, &[9_950, 9_990]), 9_700);
    }

    #[test]
    fn safe_start_waits_for_the_camera_furthest_behind() {
        // One camera's recordings only reach 9_500.
        assert_eq!(safe_start(10_000, &[9_990, 9_500, 9_980]), 9_470);
    }

    #[test]
    fn safe_start_ignores_cameras_hours_behind() {
        // A motion-only camera last recorded two hours ago.
        assert_eq!(safe_start(10_000, &[9_990, 2_800, 9_600]), 9_570);
    }

    fn ev(start: i64, end: i64, kind: Kind) -> Event {
        Event { start, end, kind }
    }

    fn rows() -> Vec<(ChannelKey, String)> {
        vec![("a".into(), "Cam A".into()), ("b".into(), "Cam B".into())]
    }

    #[test]
    fn the_last_24_hours_span_midnight() {
        let midnight = 1_000 * 86_400;
        let today: HashMap<ChannelKey, Vec<Event>> = [(
            "a".to_owned(),
            vec![
                // Started yesterday, ended today: the day lists split it.
                ev(midnight, midnight + 20, Kind::Motion),
                ev(midnight + 3600, midnight + 3610, Kind::Person),
            ],
        )]
        .into();
        let yesterday: HashMap<ChannelKey, Vec<Event>> = [(
            "a".to_owned(),
            vec![
                ev(midnight - 30, midnight - 1, Kind::Motion),
                ev(midnight - 7200, midnight - 7190, Kind::Person),
                // More than 24 hours before "now" (01:00 today).
                ev(midnight - 82_900, midnight - 82_890, Kind::Vehicle),
            ],
        )]
        .into();
        let (show, none) = ([true; 4], HashMap::new());
        let now = midnight + 3600;
        let items = recent_items(
            &rows(),
            &[(&today, &none), (&yesterday, &none)],
            &show,
            Some(now - 86_400),
        );
        let starts: Vec<i64> = items.iter().map(|i| i.start - midnight).collect();
        // Newest first; the motion across midnight is one row; the old vehicle is gone.
        assert_eq!(starts, [3600, -30, -7200]);
        assert_eq!(items[1].end, midnight + 20);
        // A single day lists everything in it.
        assert_eq!(
            recent_items(&rows(), &[(&yesterday, &none)], &show, None).len(),
            3
        );
    }

    #[test]
    fn newest_first_and_merged() {
        let mut events = HashMap::new();
        events.insert(
            "a".to_string(),
            vec![
                ev(100, 110, Kind::Person),
                ev(111, 120, Kind::Person),  // touches → merged
                ev(130, 140, Kind::Person),  // 10 s gap → separate
                ev(105, 108, Kind::Vehicle), // other kind → separate
            ],
        );
        events.insert("b".to_string(), vec![ev(115, 116, Kind::Person)]);
        let items = list_items(&rows(), (&events, &HashMap::new()), &[true; 4]);
        let summary: Vec<_> = items
            .iter()
            .map(|i| (i.key.as_str(), i.start, i.end, i.kinds[0]))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("a", 130, 140, Kind::Person),
                ("b", 115, 116, Kind::Person),
                ("a", 105, 108, Kind::Vehicle),
                ("a", 100, 120, Kind::Person),
            ]
        );
        assert_eq!(items[1].camera, "Cam B");
    }

    #[test]
    fn filters_and_cameras_on_screen() {
        let mut events = HashMap::new();
        events.insert(
            "a".to_string(),
            vec![ev(10, 20, Kind::Motion), ev(30, 40, Kind::Animal)],
        );
        events.insert("off-screen".to_string(), vec![ev(50, 60, Kind::Person)]);
        let mut show = [true; 4];
        show[Kind::Motion.index()] = false;
        let items = list_items(&rows(), (&events, &HashMap::new()), &show);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kinds, [Kind::Animal]);
    }

    #[test]
    fn durations() {
        assert_eq!(duration(5), "5 s");
        assert_eq!(duration(120), "2 min");
        assert_eq!(duration(185), "3 min 5 s");
        assert_eq!(duration(3720), "1 h 2 min");
    }
}
