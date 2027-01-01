//! Live alerts: what the NVR detects while nvrlink is open.
//!
//! [`AlertService`] runs one background task per signed-in NVR. It follows the NVR's alarm
//! pushes and turns them into [`Edge`]s: a kind of detection starting or ending on a
//! channel. If a push says only "motion", the service asks the NVR's event search a few
//! seconds later what it was (person, vehicle, …), since some firmware leaves the AI type
//! out of pushes. If no push arrives at all, it falls back to polling the event search.
//!
//! [`Alerts`] (UI side, pure) applies the user's filters and cooldown to the edges and
//! keeps the alert list.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bc::bc::xml::{Support, SupportItem};
use bc::bc_protocol::{AlarmUpdate, BcCamera};

use crate::clock::{self, Day, from_xml, to_xml};
use crate::layout::ChannelKey;
use crate::pipeline::{self, LiveOpts, Repaint};
use crate::playback::Kind;
use crate::settings;

/// Who labelled a detection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Origin {
    /// The recorder / camera (pushes and event search).
    #[default]
    Camera,
    /// nvrlink's own detector.
    Nvrlink,
    /// The camera's label, confirmed by nvrlink's detector.
    Both,
}

/// A kind of detection starting or ending on a channel, at device-local seconds `at`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edge {
    pub channel: u8,
    pub kind: Kind,
    pub active: bool,
    pub at: i64,
    pub origin: Origin,
}

/// Whether a channel has the recorder's own people / vehicle / animal detection, from the
/// recorder's per-channel support list (msg 199, `aitype`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiCaps {
    /// `aitype` says none of the built-in detections: only plain motion will ever arrive.
    NoAi,
    /// At least one built-in detection (partial AI counts: "Camera + nvrlink" covers the rest).
    HasAi,
    /// No support item or no `aitype` (older firmware, or the query failed).
    Unknown,
}

impl From<&SupportItem> for AiCaps {
    fn from(item: &SupportItem) -> Self {
        match item.has_builtin_ai() {
            Some(true) => AiCaps::HasAi,
            Some(false) => AiCaps::NoAi,
            None => AiCaps::Unknown,
        }
    }
}

/// Capabilities of `channels` from a msg 199 reply. Channels without an item are left out
/// (look them up with [`caps_of`]).
fn caps_from_support(s: &Support, channels: &[u8]) -> HashMap<u8, AiCaps> {
    s.items
        .iter()
        .filter_map(|i| u8::try_from(i.chn_id).ok().map(|ch| (ch, i)))
        .filter(|(ch, _)| channels.contains(ch))
        .map(|(ch, i)| (ch, AiCaps::from(i)))
        .collect()
}

/// A channel's capability: [`AiCaps::Unknown`] when the map has no entry.
pub fn caps_of(caps: &HashMap<u8, AiCaps>, channel: u8) -> AiCaps {
    caps.get(&channel).copied().unwrap_or(AiCaps::Unknown)
}

/// The kinds active on a channel in a push.
fn kinds_of(u: &AlarmUpdate) -> HashSet<Kind> {
    let mut k: HashSet<Kind> = u.ai.iter().map(|t| Kind::of(t)).collect();
    if u.motion {
        k.insert(Kind::Motion);
    }
    k
}

/// Turns successive pushes into start / end edges per (channel, kind).
#[derive(Default)]
pub struct Tracker {
    active: HashSet<(u8, Kind)>,
}

impl Tracker {
    pub fn update(&mut self, updates: &[AlarmUpdate], at: i64) -> Vec<Edge> {
        let mut out = Vec::new();
        for u in updates {
            let now = kinds_of(u);
            for k in Kind::ALL {
                let was = self.active.contains(&(u.channel, k));
                let is = now.contains(&k);
                if is != was {
                    out.push(Edge {
                        channel: u.channel,
                        kind: k,
                        active: is,
                        at,
                        origin: Origin::Camera,
                    });
                    if is {
                        self.active.insert((u.channel, k));
                    } else {
                        self.active.remove(&(u.channel, k));
                    }
                }
            }
        }
        out
    }

    /// Whether only plain motion (no AI kind) is active on `channel`.
    fn motion_only(&self, channel: u8) -> bool {
        self.active.contains(&(channel, Kind::Motion))
            && !Kind::ALL
                .iter()
                .any(|k| *k != Kind::Motion && self.active.contains(&(channel, *k)))
    }
}

/// One alert in the list.
#[derive(Clone, Debug, PartialEq)]
pub struct Alert {
    pub id: u64,
    pub key: ChannelKey,
    pub camera: String,
    pub kind: Kind,
    /// Device-local seconds.
    pub start: i64,
    /// `None` while still going on.
    pub end: Option<i64>,
    pub seen: bool,
    /// Who labelled it (the alert list tags nvrlink's).
    pub origin: Origin,
}

const MAX_ALERTS: usize = 500;

/// The alert list, newest first, built from edges through the user's settings.
#[derive(Default)]
pub struct Alerts {
    list: Vec<Alert>,
    next_id: u64,
}

impl Alerts {
    pub fn list(&self) -> &[Alert] {
        &self.list
    }

    pub fn unseen(&self) -> usize {
        self.list.iter().filter(|a| !a.seen).count()
    }

    pub fn mark_seen(&mut self) {
        for a in &mut self.list {
            a.seen = true;
        }
    }

    pub fn clear(&mut self) {
        self.list.clear();
    }

    /// End every alert of one device (camera keys starting with `prefix`) still marked as
    /// going on, e.g. its alert connection was replaced, so their ends will never be
    /// reported. Other devices' alerts are still followed and stay open.
    pub fn close_open(&mut self, prefix: &str, at: i64) {
        for a in &mut self.list {
            if a.end.is_none() && a.key.starts_with(prefix) {
                a.end = Some(at.max(a.start));
            }
        }
    }

    /// Apply an edge for camera `key` (named `camera`). Returns the new alert when one
    /// is raised; an edge filtered out by the settings, an ending, or a restart within
    /// the cooldown (which reopens the previous alert) returns `None`.
    pub fn apply(
        &mut self,
        key: &str,
        camera: &str,
        e: &Edge,
        s: &settings::Alerts,
    ) -> Option<Alert> {
        let latest = self
            .list
            .iter_mut()
            .find(|a| a.key == key && a.kind == e.kind);
        if !e.active {
            if let Some(a) = latest
                && a.end.is_none()
            {
                a.end = Some(e.at.max(a.start));
            }
            return None;
        }
        if !s.enabled || !s.kinds_for(key)[e.kind.index()] || !s.camera_on(key) {
            return None;
        }
        if let Some(a) = latest {
            match a.end {
                None => return None, // still going
                Some(end) if e.at - end <= i64::from(s.cooldown_s) => {
                    a.end = None; // the same activity again: extend it
                    return None;
                }
                _ => {}
            }
        }
        self.next_id += 1;
        let alert = Alert {
            id: self.next_id,
            key: key.to_owned(),
            camera: camera.to_owned(),
            kind: e.kind,
            start: e.at,
            end: None,
            seen: false,
            origin: e.origin,
        };
        self.list.insert(0, alert.clone());
        self.list.truncate(MAX_ALERTS);
        Some(alert)
    }
}

/// Where alerts are coming from, shown in Settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Connecting,
    /// Live pushes from the NVR.
    Push,
    /// No pushes: polling the event search every [`POLL_EVERY`].
    Polling,
    /// The device rejected the password, or alerts are off.
    Stopped,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::Connecting => "connecting…",
            Source::Push => "live from the recorder",
            Source::Polling => "checking the recorder every 5 s (no live events received)",
            Source::Stopped => "stopped",
        }
    }
}

const POLL_EVERY: Duration = Duration::from_secs(5);
/// Each poll searches this far back (with overlap, so nothing falls between rounds).
const POLL_WINDOW: i64 = 120;
/// Without any push for this long after subscribing, switch to polling.
const PUSH_TIMEOUT: Duration = Duration::from_secs(60);

/// A motion-only start waiting for the event search to say what it was. The recorder
/// indexes the AI type a few seconds after it sees it, so ask early and keep asking.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pending {
    /// Device-local start of the motion.
    since: i64,
    next: Instant,
    until: Instant,
}

impl Pending {
    const FIRST: Duration = Duration::from_secs(2);
    const EVERY: Duration = Duration::from_secs(2);
    const FOR: Duration = Duration::from_secs(30);

    fn new(since: i64, now: Instant) -> Self {
        Self {
            since,
            next: now + Self::FIRST,
            until: now + Self::FOR,
        }
    }

    /// Nothing found yet: schedule another try. False when it is time to give up.
    fn retry(&mut self, now: Instant) -> bool {
        self.next = now + Self::EVERY;
        self.next <= self.until
    }
}

/// The background alert task for one NVR. Dropping it stops the task.
pub struct AlertService {
    rx: Receiver<Edge>,
    source: Arc<Mutex<Source>>,
    stop: Arc<AtomicBool>,
    /// Built-in AI per channel, read once per session (empty until then).
    ai_caps: Arc<Mutex<HashMap<u8, AiCaps>>>,
}

impl Drop for AlertService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl AlertService {
    /// Start following alerts on `channels`, over a connection made with `opts`.
    pub fn start(
        opts: LiveOpts,
        channels: Vec<u8>,
        rt: &tokio::runtime::Handle,
        repaint: Repaint,
    ) -> Self {
        let (tx, rx) = channel();
        let source = Arc::new(Mutex::new(Source::Connecting));
        let stop = Arc::new(AtomicBool::new(false));
        let ai_caps = Arc::new(Mutex::new(HashMap::new()));
        let task = Task {
            ai_caps: ai_caps.clone(),
            opts,
            channels,
            tx,
            source: source.clone(),
            stop: stop.clone(),
            repaint,
        };
        rt.spawn(task.run());
        Self {
            rx,
            source,
            stop,
            ai_caps,
        }
    }

    /// Edges received since the last call, in display time.
    pub fn drain(&self) -> Vec<Edge> {
        self.rx.try_iter().collect()
    }

    /// Which channels have the recorder's own AI (look up with [`caps_of`]).
    pub fn ai_caps(&self) -> HashMap<u8, AiCaps> {
        self.ai_caps.lock().unwrap().clone()
    }

    pub fn source(&self) -> Source {
        *self.source.lock().unwrap()
    }

    /// The display time now.
    pub fn now_local(&self) -> i64 {
        clock::now_display()
    }
}

struct Task {
    ai_caps: Arc<Mutex<HashMap<u8, AiCaps>>>,
    opts: LiveOpts,
    channels: Vec<u8>,
    tx: Sender<Edge>,
    source: Arc<Mutex<Source>>,
    stop: Arc<AtomicBool>,
    repaint: Repaint,
}

/// Whether a motion-only start on `channel` is worth asking the event search about: not on
/// channels known to have no AI, where it could only ever answer "motion".
fn wants_classify(tracker: &Tracker, caps: &HashMap<u8, AiCaps>, channel: u8) -> bool {
    caps_of(caps, channel) != AiCaps::NoAi && tracker.motion_only(channel)
}

/// One entry per kind: the earliest start, and an end only if every part has ended
/// (then the latest end).
fn merge_by_kind(
    items: impl Iterator<Item = (Kind, i64, Option<i64>)>,
) -> Vec<(Kind, i64, Option<i64>)> {
    let mut out: Vec<(Kind, i64, Option<i64>)> = Vec::new();
    for (kind, start, end) in items {
        match out.iter_mut().find(|(k, _, _)| *k == kind) {
            Some((_, s, e)) => {
                *s = (*s).min(start);
                *e = match (*e, end) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                };
            }
            None => out.push((kind, start, end)),
        }
    }
    out
}

/// What the UI has been told is going on, per connection.
#[derive(Default)]
struct State {
    /// (channel, kind) with a start edge sent and no end yet.
    open: HashSet<(u8, Kind)>,
    /// Device UTC offset, for timestamps.
    offset: i64,
    /// The session got as far as receiving alarm pushes.
    connected: bool,
}

impl State {
    fn apply(&mut self, edges: &[Edge]) {
        for e in edges {
            if e.active {
                self.open.insert((e.channel, e.kind));
            } else {
                self.open.remove(&(e.channel, e.kind));
            }
        }
    }
}

impl Task {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn set_source(&self, s: Source) {
        *self.source.lock().unwrap() = s;
        (self.repaint)();
    }

    /// The device's offset when it is no longer `offset`: its clock was set, or a new
    /// sign-in read it again.
    fn new_offset(&self, offset: i64) -> Option<i64> {
        self.opts.guard.offset().filter(|o| *o != offset)
    }

    /// Send edges, in the time of a device at `offset`, to the UI in display time. False
    /// once the UI side is gone.
    fn send(&self, edges: impl IntoIterator<Item = Edge>, offset: i64) -> bool {
        let shift = offset - clock::display_offset();
        let mut any = false;
        for mut e in edges {
            e.at -= shift;
            if self.tx.send(e).is_err() {
                return false;
            }
            any = true;
        }
        if any {
            (self.repaint)();
        }
        true
    }

    async fn run(self) {
        let mut backoff = Duration::from_secs(2);
        let mut state = State::default();
        while !self.stopped() {
            state.connected = false;
            let r = self.session(&mut state).await;
            // Whatever was going on can't be followed any more: end it, so the same
            // camera and kind can alert again after reconnecting.
            let now = clock::now_local(state.offset);
            let ends: Vec<Edge> = state
                .open
                .drain()
                .map(|(channel, kind)| Edge {
                    channel,
                    kind,
                    active: false,
                    at: now,
                    origin: Origin::Camera,
                })
                .collect();
            if !self.send(ends, state.offset) {
                return;
            }
            match r {
                Ok(()) => return, // stopped
                Err(e) if pipeline::is_fatal(&e) => {
                    log::info!("alerts stopped: {e}");
                    self.set_source(Source::Stopped);
                    return;
                }
                Err(e) => {
                    if state.connected {
                        backoff = Duration::from_secs(2); // it worked for a while
                    }
                    log::info!("alerts: {e:#}; reconnecting in {backoff:?}");
                    self.set_source(Source::Connecting);
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(120));
        }
    }

    /// One connection's worth of following alerts. `Ok` only when stopped.
    async fn session(&self, state: &mut State) -> anyhow::Result<()> {
        let cam = pipeline::connect(&self.opts).await?;
        // Without the clock, alert times would be off: fail and retry the session.
        state.offset = pipeline::device_offset(&self.opts.guard, &cam)
            .await?
            .unwrap_or(0);
        let mut offset = state.offset;
        clock::adopt_display_offset(offset);
        let caps = self.read_ai_caps(&cam).await;
        let mut pushes = cam.listen_alarms().await?;
        self.set_source(Source::Push);
        let mut tracker = Tracker::default();
        // Motion-only starts still to classify.
        let mut classify: HashMap<u8, Pending> = HashMap::new();
        // AI kinds learnt from the event search that are still going on; they end with
        // the channel's motion.
        let mut classified: HashSet<(u8, Kind)> = HashSet::new();
        let mut got_push = false;
        let subscribed = Instant::now();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            if self.stopped() {
                return Ok(());
            }
            tokio::select! {
                msg = pushes.recv() => {
                    if let Some(o) = self.new_offset(offset) {
                        (offset, state.offset) = (o, o);
                        classify.clear(); // it waits under the old time
                    }
                    let updates = match msg {
                        Some(Ok(u)) => u,
                        Some(Err(e)) => return Err(e.into()),
                        None => anyhow::bail!("alarm stream ended"),
                    };
                    got_push = true;
                    // Pushes arrive: this connection works (resets the reconnect backoff).
                    state.connected = true;
                    let now = clock::now_local(offset);
                    let wanted: Vec<AlarmUpdate> = updates
                        .into_iter()
                        .filter(|u| self.channels.contains(&u.channel))
                        .collect();
                    let mut edges = tracker.update(&wanted, now);
                    let mut extra = Vec::new();
                    for e in &edges {
                        if e.active
                            && e.kind == Kind::Motion
                            && wants_classify(&tracker, &caps, e.channel)
                        {
                            classify.insert(e.channel, Pending::new(now, Instant::now()));
                        }
                        if e.active && e.kind != Kind::Motion {
                            // The push said what it is: no need to ask.
                            classify.remove(&e.channel);
                        }
                        // Pushes now report this kind themselves.
                        classified.remove(&(e.channel, e.kind));
                        if !e.active && e.kind == Kind::Motion {
                            // A pending classification still runs (short events count
                            // too); it reports them as over.
                            classified.retain(|&(ch, kind)| {
                                if ch != e.channel {
                                    return true;
                                }
                                extra.push(Edge { channel: ch, kind, active: false, at: now, origin: Origin::Camera });
                                false
                            });
                        }
                    }
                    edges.extend(extra);
                    state.apply(&edges);
                    if !self.send(edges, offset) {
                        return Ok(());
                    }
                }
                _ = tick.tick() => {
                    // A connection closed cleanly ends no subscription: notice it here.
                    if cam.is_closed() {
                        anyhow::bail!("connection closed");
                    }
                    if let Some(o) = self.new_offset(offset) {
                        (offset, state.offset) = (o, o);
                        classify.clear();
                    }
                    if !got_push && subscribed.elapsed() > PUSH_TIMEOUT {
                        self.set_source(Source::Polling);
                        return self.poll(&cam, state).await;
                    }
                    let due: Vec<(u8, i64)> = classify
                        .iter()
                        .filter(|(_, p)| Instant::now() >= p.next)
                        .map(|(ch, p)| (*ch, p.since))
                        .collect();
                    for (ch, since) in due {
                        let mut edges = Vec::new();
                        let motion_on = tracker.active.contains(&(ch, Kind::Motion));
                        let found = self.classify(&cam, offset, ch, since).await;
                        if found.is_empty() {
                            // Not indexed yet (or plain motion): ask again shortly.
                            if !classify.get_mut(&ch).is_some_and(|p| p.retry(Instant::now())) {
                                classify.remove(&ch);
                            }
                            continue;
                        }
                        classify.remove(&ch);
                        let now = clock::now_local(offset);
                        for (kind, start, end) in found {
                            if state.open.contains(&(ch, kind)) {
                                continue; // already known (from a push or earlier)
                            }
                            edges.push(Edge { channel: ch, kind, active: true, at: start, origin: Origin::Camera });
                            // With the motion over, nothing would end it later.
                            let end = end.or((!motion_on).then_some(now));
                            match end {
                                Some(end) => {
                                    edges.push(Edge { channel: ch, kind, active: false, at: end, origin: Origin::Camera })
                                }
                                None => {
                                    classified.insert((ch, kind));
                                }
                            }
                        }
                        state.apply(&edges);
                        if !self.send(edges, offset) {
                            return Ok(());
                        }
                    }
                }
            }
        }
    }

    /// Read each channel's built-in AI from the recorder (msg 199) and publish it for
    /// [`AlertService::ai_caps`]. A failed query leaves every channel unknown.
    async fn read_ai_caps(&self, cam: &BcCamera) -> HashMap<u8, AiCaps> {
        let caps = match cam.get_support().await {
            Ok(s) => caps_from_support(&s, &self.channels),
            Err(e) => {
                log::info!("alerts: support query failed ({e}); built-in AI unknown");
                HashMap::new()
            }
        };
        *self.ai_caps.lock().unwrap() = caps.clone();
        caps
    }

    /// What a motion-only event on `channel` since `since` was, from the event search:
    /// AI kinds with their start and, if over, end.
    async fn classify(
        &self,
        cam: &BcCamera,
        offset: i64,
        channel: u8,
        since: i64,
    ) -> Vec<(Kind, i64, Option<i64>)> {
        let now = clock::now_local(offset);
        let found = cam
            .search_alarms_on(channel, to_xml(since - 30), to_xml(now))
            .await
            .unwrap_or_default();
        merge_by_kind(found.iter().filter_map(|a| {
            let kind = Kind::of(a.alarm_type.as_deref()?);
            let start = from_xml(a.start_time.as_ref()?).max(since - 30);
            let end = a.end_time.as_ref().map(from_xml).filter(|e| *e < now - 1);
            // Only events overlapping this motion, not earlier ones in the window.
            let overlaps = end.is_none_or(|e| e >= since);
            (kind != Kind::Motion && overlaps).then_some((kind, start, end))
        }))
    }

    /// Fallback without pushes: check today's events every [`POLL_EVERY`] and report the
    /// new ones. `Ok` only when stopped.
    async fn poll(&self, cam: &BcCamera, state: &mut State) -> anyhow::Result<()> {
        let mut seen: HashSet<(u8, Kind, i64)> = HashSet::new();
        let mut first = true;
        loop {
            if self.stopped() {
                return Ok(());
            }
            if let Some(o) = self.new_offset(state.offset) {
                state.offset = o;
                first = true; // other times are searched now: learn what is there
            }
            let offset = state.offset;
            let now = clock::now_local(offset);
            // Only the last few minutes: new events start within them, and searching the
            // whole day would grow heavier with every event.
            let from = (now - POLL_WINDOW).max(Day::from_local(now).start());
            let mut edges = Vec::new();
            for &ch in &self.channels {
                let found = cam.search_alarms_on(ch, to_xml(from), to_xml(now)).await?;
                for a in found {
                    let (Some(s), Some(t)) = (&a.start_time, &a.alarm_type) else {
                        continue;
                    };
                    let kind = Kind::of(t);
                    let start = from_xml(s);
                    // The first round only learns what already happened.
                    if seen.insert((ch, kind, start)) && !first {
                        let end = a.end_time.as_ref().map(from_xml).unwrap_or(now);
                        edges.push(Edge {
                            channel: ch,
                            kind,
                            active: true,
                            at: start,
                            origin: Origin::Camera,
                        });
                        edges.push(Edge {
                            channel: ch,
                            kind,
                            active: false,
                            at: end,
                            origin: Origin::Camera,
                        });
                    }
                }
            }
            first = false;
            state.connected = true; // a search round worked
            if !self.send(edges, offset) {
                return Ok(());
            }
            let wake = Instant::now() + POLL_EVERY;
            while Instant::now() < wake {
                if self.stopped() {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_asks_early_and_keeps_asking() {
        let t0 = Instant::now();
        let mut p = Pending::new(1000, t0);
        assert_eq!(
            p.next - t0,
            Duration::from_secs(2),
            "first ask after 2 s, not 12"
        );
        let mut tries = 1;
        let mut now = p.next;
        while p.retry(now) {
            tries += 1;
            now = p.next;
        }
        assert_eq!(tries, 15, "every 2 s for 30 s");
        assert!(now - t0 <= Duration::from_secs(30));
    }

    #[test]
    fn alerts_follow_a_clock_that_is_set() {
        let guard = pipeline::LoginGuard::new(false);
        let (tx, rx) = channel();
        let task = Task {
            ai_caps: Default::default(),
            opts: LiveOpts {
                host: [192, 0, 2, 10].into(),
                port: 9000,
                user: "admin".into(),
                password: Arc::default(),
                channel: 0,
                stream: bc::bc_protocol::StreamKind::Sub,
                handle: None,
                guard: guard.clone(),
            },
            channels: vec![0],
            tx,
            source: Arc::new(Mutex::new(Source::Push)),
            stop: Arc::default(),
            repaint: Arc::new(|| {}),
        };
        guard.set_offset(3600);
        assert_eq!(task.new_offset(3600), None);
        guard.set_offset(7200);
        assert_eq!(task.new_offset(3600), Some(7200));
        // While it is being read again there is nothing better than the old one.
        guard.set_offset(i64::MIN);
        assert_eq!(task.new_offset(3600), None);
        // The same moment, sent before and after: the same display time.
        let edge = |at| Edge {
            channel: 0,
            kind: Kind::Motion,
            active: true,
            at,
            origin: Origin::Camera,
        };
        assert!(task.send([edge(10_000 + 3600)], 3600));
        assert!(task.send([edge(10_000 + 7200)], 7200));
        let want = 10_000 + clock::display_offset();
        assert_eq!(
            rx.try_iter().map(|e| e.at).collect::<Vec<_>>(),
            [want, want]
        );
    }

    #[test]
    fn built_in_ai_from_the_support_list() {
        let item = |chn_id, ai_type| SupportItem {
            chn_id,
            ai_type,
            ..Default::default()
        };
        // aitype 0 = no AI; 6067 = people + dog_cat; channel 2 has no aitype; 3 no item.
        let s = Support {
            items: vec![item(0, Some(0)), item(1, Some(6067)), item(2, None)],
            ..Default::default()
        };
        let caps = caps_from_support(&s, &[0, 1, 2, 3]);
        assert_eq!(caps_of(&caps, 0), AiCaps::NoAi);
        assert_eq!(caps_of(&caps, 1), AiCaps::HasAi);
        assert_eq!(caps_of(&caps, 2), AiCaps::Unknown);
        assert_eq!(caps_of(&caps, 3), AiCaps::Unknown);
        // Only the vehicle bit (value 4) also counts as AI; face (8) alone does not.
        assert_eq!(AiCaps::from(&item(0, Some(4))), AiCaps::HasAi);
        assert_eq!(AiCaps::from(&item(0, Some(8))), AiCaps::NoAi);
        // Channels outside the signed-in set are ignored.
        assert!(!caps_from_support(&s, &[1]).contains_key(&0));
    }

    #[test]
    fn classify_is_skipped_on_channels_without_ai() {
        let mut t = Tracker::default();
        t.update(&[up(0, true, &[]), up(1, true, &[]), up(2, true, &[])], 10);
        let caps = HashMap::from([(0, AiCaps::NoAi), (1, AiCaps::HasAi)]);
        assert!(!wants_classify(&t, &caps, 0), "no AI: nothing to ask");
        assert!(wants_classify(&t, &caps, 1));
        assert!(wants_classify(&t, &caps, 2), "unknown: ask as before");
        // A push that already names the kind needs no search either way.
        t.update(&[up(1, true, &["people"])], 11);
        assert!(!wants_classify(&t, &caps, 1));
    }

    fn up(channel: u8, motion: bool, ai: &[&str]) -> AlarmUpdate {
        AlarmUpdate {
            channel,
            motion,
            ai: ai.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn tracker_reports_starts_and_ends() {
        let mut t = Tracker::default();
        assert!(
            t.update(&[up(0, false, &[]), up(1, false, &[])], 0)
                .is_empty()
        );
        let e = t.update(&[up(0, true, &["people"])], 10);
        assert_eq!(e.len(), 2);
        assert!(e.iter().all(|e| e.active && e.channel == 0 && e.at == 10));
        assert!(e.iter().any(|e| e.kind == Kind::Person));
        assert!(!t.motion_only(0));
        // Same state again: nothing new.
        assert!(t.update(&[up(0, true, &["people"])], 11).is_empty());
        // The person leaves, motion continues.
        let e = t.update(&[up(0, true, &[])], 20);
        assert_eq!(
            e,
            vec![Edge {
                channel: 0,
                kind: Kind::Person,
                active: false,
                at: 20,
                origin: Origin::Camera
            }]
        );
        assert!(t.motion_only(0));
    }

    fn edge(kind: Kind, active: bool, at: i64) -> Edge {
        Edge {
            channel: 0,
            kind,
            active,
            at,
            origin: Origin::Camera,
        }
    }

    #[test]
    fn alerts_follow_settings_and_cooldown() {
        let s = settings::Alerts::default(); // motion off, cooldown 30 s
        let mut a = Alerts::default();
        // Plain motion is off by default.
        assert!(
            a.apply("k", "Cam", &edge(Kind::Motion, true, 0), &s)
                .is_none()
        );
        let first = a.apply("k", "Cam", &edge(Kind::Person, true, 100), &s);
        assert!(first.is_some());
        assert_eq!(a.unseen(), 1);
        // Still going: no second alert.
        assert!(
            a.apply("k", "Cam", &edge(Kind::Person, true, 105), &s)
                .is_none()
        );
        a.apply("k", "Cam", &edge(Kind::Person, false, 110), &s);
        assert_eq!(a.list()[0].end, Some(110));
        // Back within the cooldown: the same alert reopens.
        assert!(
            a.apply("k", "Cam", &edge(Kind::Person, true, 130), &s)
                .is_none()
        );
        assert_eq!(a.list().len(), 1);
        assert_eq!(a.list()[0].end, None);
        a.apply("k", "Cam", &edge(Kind::Person, false, 140), &s);
        // After the cooldown: a new alert.
        assert!(
            a.apply("k", "Cam", &edge(Kind::Person, true, 200), &s)
                .is_some()
        );
        assert_eq!(a.list().len(), 2);
        assert_eq!(a.list()[0].start, 200, "newest first");
        a.mark_seen();
        assert_eq!(a.unseen(), 0);
    }

    #[test]
    fn closing_open_alerts_lets_them_fire_again() {
        let s = settings::Alerts::default();
        let mut a = Alerts::default();
        assert!(
            a.apply("k", "Cam", &edge(Kind::Person, true, 100), &s)
                .is_some()
        );
        // The connection was replaced while the person was in view: no end ever came.
        a.close_open("k", 0);
        assert_eq!(a.list()[0].end, Some(100));
        assert!(
            a.apply("k", "Cam", &edge(Kind::Person, true, 500), &s)
                .is_some()
        );
    }

    #[test]
    fn closing_one_devices_alerts_leaves_the_others_open() {
        let s = settings::Alerts::default();
        let mut a = Alerts::default();
        a.apply(
            "192.0.2.10:9000/ch0",
            "Cam",
            &edge(Kind::Person, true, 100),
            &s,
        );
        a.apply(
            "192.0.2.11:9000/ch0",
            "Cam",
            &edge(Kind::Person, true, 110),
            &s,
        );
        a.close_open("192.0.2.10:9000/", 200);
        let end = |k: &str| a.list().iter().find(|x| x.key == k).unwrap().end;
        assert_eq!(end("192.0.2.10:9000/ch0"), Some(200));
        assert_eq!(end("192.0.2.11:9000/ch0"), None);
    }

    #[test]
    fn classification_merges_parts_of_a_kind() {
        let m = merge_by_kind(
            [
                (Kind::Person, 100, Some(105)),
                (Kind::Person, 120, None),
                (Kind::Vehicle, 110, Some(115)),
                (Kind::Vehicle, 112, Some(130)),
            ]
            .into_iter(),
        );
        assert_eq!(
            m,
            vec![(Kind::Person, 100, None), (Kind::Vehicle, 110, Some(130))]
        );
    }

    #[test]
    fn camera_and_master_switches() {
        let mut s = settings::Alerts::default();
        let mut a = Alerts::default();
        s.set_camera("k", false);
        assert!(
            a.apply("k", "Cam", &edge(Kind::Person, true, 0), &s)
                .is_none()
        );
        assert!(
            a.apply("other", "Cam 2", &edge(Kind::Person, true, 0), &s)
                .is_some()
        );
        s.enabled = false;
        assert!(
            a.apply("third", "Cam 3", &edge(Kind::Person, true, 0), &s)
                .is_none()
        );
    }

    #[test]
    fn a_camera_with_its_own_kinds_filters_by_them() {
        let mut s = settings::Alerts::default();
        let mut a = Alerts::default();
        // "road" alerts on vehicles only; "door" follows the shared choice.
        s.set_own_kinds("road", true);
        let mut vehicles = [false; 4];
        vehicles[Kind::Vehicle.index()] = true;
        s.camera_kinds.insert("road".into(), vehicles);
        assert!(
            a.apply("road", "Road", &edge(Kind::Person, true, 0), &s)
                .is_none()
        );
        assert!(
            a.apply("road", "Road", &edge(Kind::Vehicle, true, 0), &s)
                .is_some()
        );
        assert!(
            a.apply("door", "Door", &edge(Kind::Person, true, 0), &s)
                .is_some()
        );
    }
}
