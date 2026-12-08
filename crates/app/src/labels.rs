//! Merging the recorder's AI labels with nvrlink's own: a pure state machine.
//!
//! [`Merger`] sits between the alert edges and [`crate::alerts::Alerts`]. Per camera it
//! follows an *event* (from a motion start until the motion is over and the recorder's late
//! labels have had time to arrive) and, depending on the event's [`Mode`], passes, holds or
//! drops the camera's AI edges, asks for detector bursts, and turns the detector's verdicts
//! into edges of its own. It never reads a clock, settings or the detector: callers pass
//! `now` (device-local seconds, the same basis as edges), the mode and the verdicts, so the
//! rules are fully unit-tested.
//!
//! Rules (plan D4):
//! - An event opens on a motion start (or an AI start with no event open) and closes at the
//!   later of the motion's end and start + [`CLASSIFY_WINDOW`], plus [`TAIL`].
//! - The mode is fixed for the life of an event, so a settings change applies to the next.
//! - Each (camera, kind) records which sources hold it open: a start edge is sent when the
//!   first opens it and an end when the last closes it. nvrlink's kinds end with the motion.
//! - Plain motion edges always pass: the user's Motion filter decides.
//! - Camera: pass through, no bursts. nvrlink: camera AI edges dropped. Either: both pass.
//!   Both: a camera kind is held until the event has a verdict, then sent only if nvrlink
//!   found that kind too. If nvrlink can't check (a failed verdict, or none by the event's
//!   end) the camera's label passes ("fails open").
//! - While motion goes on and nvrlink has found nothing, another burst is asked for every
//!   [`RECHECK_EVERY`] seconds, up to [`MAX_BURSTS`] per event.

use std::collections::HashMap;

use crate::alerts::{Edge, Origin};
use crate::layout::ChannelKey;
use crate::playback::Kind;
use crate::settings::Mode;

/// How long after a motion start the recorder may still add AI kinds (its event search is
/// retried for this long).
const CLASSIFY_WINDOW: i64 = 30;
/// Grace after the window / motion end for the last label or verdict to arrive.
const TAIL: i64 = 2;
/// Seconds between re-checks while nothing has been found.
const RECHECK_EVERY: i64 = 10;
/// Bursts per event, the first included.
const MAX_BURSTS: u8 = 6;
/// A burst with no verdict after this long is treated as lost, so re-checks can go on.
const BURST_STALE: i64 = 20;

/// What the detector concluded about one burst.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Kinds of moving objects found (empty: nothing).
    Found(Vec<Kind>),
    /// The detector couldn't look (busy, no video, model gone, ...).
    Failed,
}

/// What the caller has to do after feeding the merger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Give this edge to `Alerts::apply` for camera `key`.
    Emit(ChannelKey, Edge),
    /// Capture frames of camera `key` and report a [`Verdict`] for `event`.
    Burst {
        key: ChannelKey,
        channel: u8,
        event: u64,
    },
}

#[derive(Clone, Copy, Default)]
struct Holders {
    camera: bool,
    nvrlink: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Who {
    Camera,
    Nvrlink,
}

/// A camera kind held back until the verdict, with its end if that already came.
struct Held {
    kind: Kind,
    at: i64,
    end: Option<i64>,
}

struct Event {
    id: u64,
    mode: Mode,
    /// Device-local time of the first edge: the time nvrlink's kinds are reported at.
    start: i64,
    motion_open: bool,
    motion_end: Option<i64>,
    /// "Always watch" sees movement on this camera (its own flag, like `motion_open`).
    watch_open: bool,
    watch_end: Option<i64>,
    /// Kinds nvrlink found so far.
    found: Vec<Kind>,
    /// A verdict (not a failure) arrived.
    checked: bool,
    /// The latest verdict was a failure and no later one succeeded.
    failed: bool,
    bursts: u8,
    next_burst: i64,
    /// When the burst in flight was asked for.
    inflight: Option<i64>,
    held: Vec<Held>,
}

impl Event {
    fn new(id: u64, mode: Mode, start: i64) -> Self {
        Self {
            id,
            mode,
            start,
            motion_open: false,
            motion_end: None,
            watch_open: false,
            watch_end: None,
            found: Vec::new(),
            checked: false,
            failed: false,
            bursts: 0,
            next_burst: 0,
            inflight: None,
            held: Vec::new(),
        }
    }

    /// Something (the camera's motion or the watch) still sees movement.
    fn active(&self) -> bool {
        self.motion_open || self.watch_open
    }

    /// When the movement last ended, if it has.
    fn last_end(&self) -> Option<i64> {
        self.motion_end.max(self.watch_end)
    }

    fn deadline(&self) -> i64 {
        self.last_end()
            .unwrap_or(self.start)
            .max(self.start + CLASSIFY_WINDOW)
            + TAIL
    }

    fn wants_recheck(&self, now: i64) -> bool {
        self.mode != Mode::Camera
            && self.active()
            && self.inflight.is_none()
            && self.bursts < MAX_BURSTS
            && now >= self.next_burst
            && self.found.is_empty()
    }

    fn started_burst(&mut self, now: i64) {
        self.bursts += 1;
        self.next_burst = now + RECHECK_EVERY;
        self.inflight = Some(now);
    }

    /// Send the held camera kinds. `confirm`: only those nvrlink found, tagged
    /// [`Origin::Both`]; otherwise all of them as the camera's own (failing open).
    fn release(&mut self, sink: &mut Sink) {
        let confirm = self.checked;
        for h in std::mem::take(&mut self.held) {
            if confirm && !self.found.contains(&h.kind) {
                continue;
            }
            let origin = if confirm {
                Origin::Both
            } else {
                Origin::Camera
            };
            sink.open(h.kind, Who::Camera, h.at, origin);
            if let Some(end) = h.end {
                sink.close(h.kind, Who::Camera, end, origin);
            }
        }
    }
}

#[derive(Default)]
struct Cam {
    channel: u8,
    holders: HashMap<Kind, Holders>,
    event: Option<Event>,
}

/// Collects the actions of one call and keeps the holder bookkeeping.
struct Sink<'a> {
    key: &'a str,
    channel: u8,
    holders: &'a mut HashMap<Kind, Holders>,
    out: &'a mut Vec<Action>,
}

impl Sink<'_> {
    fn edge(&mut self, kind: Kind, active: bool, at: i64, origin: Origin) {
        self.out.push(Action::Emit(
            self.key.to_owned(),
            Edge {
                channel: self.channel,
                kind,
                active,
                at,
                origin,
            },
        ));
    }

    /// `who` starts holding `kind` open; the start edge goes out if it is the first.
    fn open(&mut self, kind: Kind, who: Who, at: i64, origin: Origin) {
        let h = self.holders.entry(kind).or_default();
        let first = !h.camera && !h.nvrlink;
        match who {
            Who::Camera => h.camera = true,
            Who::Nvrlink => h.nvrlink = true,
        }
        if first {
            self.edge(kind, true, at, origin);
        }
    }

    /// `who` lets go of `kind`; the end edge goes out if it was the last. No-op if it
    /// didn't hold it.
    fn close(&mut self, kind: Kind, who: Who, at: i64, origin: Origin) {
        let Some(h) = self.holders.get_mut(&kind) else {
            return;
        };
        let held = match who {
            Who::Camera => std::mem::take(&mut h.camera),
            Who::Nvrlink => std::mem::take(&mut h.nvrlink),
        };
        if held && !h.camera && !h.nvrlink {
            self.holders.remove(&kind);
            self.edge(kind, false, at, origin);
        }
    }

    /// End every kind nvrlink holds.
    fn close_nvrlink(&mut self, at: i64) {
        for kind in Kind::ALL {
            if self.holders.get(&kind).is_some_and(|h| h.nvrlink) {
                self.close(kind, Who::Nvrlink, at, Origin::Nvrlink);
            }
        }
    }

    fn burst(&mut self, event: u64) {
        self.out.push(Action::Burst {
            key: self.key.to_owned(),
            channel: self.channel,
            event,
        });
    }
}

/// Per-camera event state. Create one for the app; feed it edges, verdicts and clock ticks.
#[derive(Default)]
pub struct Merger {
    cams: HashMap<ChannelKey, Cam>,
    next_event: u64,
}

impl Merger {
    /// An edge from the recorder for camera `key`, at device-local time `now`. `mode` is
    /// what the camera's settings resolve to now; it only matters when this edge opens an
    /// event.
    pub fn on_edge(&mut self, key: &str, mode: Mode, e: &Edge, now: i64) -> Vec<Action> {
        let mut out = Vec::new();
        let cam = self.cams.entry(key.to_owned()).or_default();
        cam.channel = e.channel;
        let Cam {
            channel,
            holders,
            event,
        } = cam;
        let mut sink = Sink {
            key,
            channel: *channel,
            holders,
            out: &mut out,
        };
        if e.active {
            if event.is_none() {
                self.next_event += 1;
                let mut ev = Event::new(self.next_event, mode, e.at);
                if mode != Mode::Camera {
                    ev.started_burst(now);
                    sink.burst(ev.id);
                }
                *event = Some(ev);
            }
            let ev = event.as_mut().expect("event opened above");
            Self::start(ev, &mut sink, e);
        } else {
            if let Some(ev) = event.as_mut() {
                if e.kind == Kind::Motion {
                    ev.motion_open = false;
                    ev.motion_end = Some(e.at);
                    // The watch may still see movement: then nvrlink's kinds go on.
                    if !ev.watch_open {
                        sink.close_nvrlink(e.at);
                    }
                }
                if let Some(h) = ev.held.iter_mut().find(|h| h.kind == e.kind) {
                    h.end = Some(e.at); // decided with the start, at the verdict
                    return out;
                }
            }
            sink.close(e.kind, Who::Camera, e.at, Origin::Camera);
        }
        out
    }

    /// "Always watch" saw movement start (`active`) or end on camera `key` at device-local
    /// time `now`. It opens an event like a motion start, with a burst, but sends no Motion
    /// edge: the watch only triggers checks. A start is taken for a camera whose labels are
    /// nvrlink's (`Nvrlink` or `Either`); `Camera` and `Both` ignore it. An end is applied
    /// to an existing event in every mode.
    pub fn on_watch(
        &mut self,
        key: &str,
        channel: u8,
        mode: Mode,
        active: bool,
        now: i64,
    ) -> Vec<Action> {
        let mut out = Vec::new();
        // Only a start is gated on the mode. The mode is recomputed per frame and reads
        // `Camera` for a moment while the model reloads, so an end must still reach an
        // event the watch opened, or it would stay open for good.
        let ours = matches!(mode, Mode::Nvrlink | Mode::Either);
        if active && !ours {
            return out;
        }
        if !active && self.cams.get(key).is_none_or(|c| c.event.is_none()) {
            return out;
        }
        let cam = self.cams.entry(key.to_owned()).or_default();
        cam.channel = channel;
        let Cam {
            channel,
            holders,
            event,
        } = cam;
        let mut sink = Sink {
            key,
            channel: *channel,
            holders,
            out: &mut out,
        };
        if active {
            if event.is_none() {
                self.next_event += 1;
                let mut ev = Event::new(self.next_event, mode, now);
                ev.started_burst(now);
                sink.burst(ev.id);
                *event = Some(ev);
            }
            if let Some(ev) = event.as_mut() {
                ev.watch_open = true;
                ev.watch_end = None;
            }
        } else if let Some(ev) = event.as_mut() {
            ev.watch_open = false;
            ev.watch_end = Some(now);
            if !ev.motion_open {
                sink.close_nvrlink(now);
            }
        }
        out
    }

    fn start(ev: &mut Event, sink: &mut Sink, e: &Edge) {
        if e.kind == Kind::Motion {
            ev.motion_open = true;
            ev.motion_end = None;
            sink.open(Kind::Motion, Who::Camera, e.at, Origin::Camera);
            return;
        }
        match ev.mode {
            Mode::Camera | Mode::Either => sink.open(e.kind, Who::Camera, e.at, Origin::Camera),
            Mode::Nvrlink => {}
            Mode::Both if ev.checked => {
                if ev.found.contains(&e.kind) {
                    sink.open(e.kind, Who::Camera, e.at, Origin::Both);
                }
            }
            Mode::Both if ev.failed => sink.open(e.kind, Who::Camera, e.at, Origin::Camera),
            Mode::Both => {
                if !ev.held.iter().any(|h| h.kind == e.kind) {
                    ev.held.push(Held {
                        kind: e.kind,
                        at: e.at,
                        end: None,
                    });
                }
            }
        }
    }

    /// The detector's verdict for a burst. Ignored when `event` isn't the camera's current
    /// event any more (it closed meanwhile).
    pub fn on_verdict(&mut self, key: &str, event: u64, v: Verdict) -> Vec<Action> {
        let mut out = Vec::new();
        let Some(cam) = self.cams.get_mut(key) else {
            return out;
        };
        let Cam {
            channel,
            holders,
            event: current,
        } = cam;
        let Some(ev) = current.as_mut().filter(|e| e.id == event) else {
            return out;
        };
        let mut sink = Sink {
            key,
            channel: *channel,
            holders,
            out: &mut out,
        };
        ev.inflight = None;
        match v {
            Verdict::Failed => {
                if !ev.checked {
                    ev.failed = true;
                    if ev.mode == Mode::Both {
                        ev.release(&mut sink);
                    }
                }
            }
            Verdict::Found(kinds) => {
                ev.checked = true;
                ev.failed = false;
                let new: Vec<Kind> = kinds
                    .into_iter()
                    .filter(|k| *k != Kind::Motion && !ev.found.contains(k))
                    .collect();
                ev.found.extend(&new);
                match ev.mode {
                    Mode::Both => ev.release(&mut sink),
                    Mode::Nvrlink | Mode::Either => {
                        for kind in new {
                            sink.open(kind, Who::Nvrlink, ev.start, Origin::Nvrlink);
                            // The movement is already over: nothing would end it later.
                            if let (false, Some(end)) = (ev.active(), ev.last_end()) {
                                sink.close(kind, Who::Nvrlink, end, Origin::Nvrlink);
                            }
                        }
                    }
                    Mode::Camera => {}
                }
            }
        }
        out
    }

    /// Advance the clock: close finished events (a camera kind still held with no verdict
    /// passes as the camera's own) and ask for re-check bursts. Call about once a second.
    pub fn tick(&mut self, now: i64) -> Vec<Action> {
        let mut out = Vec::new();
        for (key, cam) in &mut self.cams {
            let Cam {
                channel,
                holders,
                event,
            } = cam;
            let Some(ev) = event.as_mut() else {
                continue;
            };
            let mut sink = Sink {
                key,
                channel: *channel,
                holders,
                out: &mut out,
            };
            if ev.inflight.is_some_and(|t| now - t >= BURST_STALE) {
                ev.inflight = None;
            }
            if !ev.active() && now >= ev.deadline() {
                if ev.mode == Mode::Both {
                    ev.release(&mut sink);
                }
                sink.close_nvrlink(ev.last_end().unwrap_or(now));
                *event = None;
            } else if ev.wants_recheck(now) {
                ev.started_burst(now);
                sink.burst(ev.id);
            }
        }
        out
    }

    /// Whether any camera has an open event (so [`Merger::tick`] still has work to do).
    pub fn has_events(&self) -> bool {
        self.cams.values().any(|c| c.event.is_some())
    }

    /// Forget every camera whose key starts with `prefix` (a device signed out). Their
    /// open alerts are ended by the caller (`Alerts::close_open`).
    pub fn forget(&mut self, prefix: &str) {
        self.cams.retain(|k, _| !k.starts_with(prefix));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alerts::{Alert, Alerts};
    use crate::settings;

    const K: &str = "192.0.2.10:9000/ch0";

    fn edge(kind: Kind, active: bool, at: i64) -> Edge {
        Edge {
            channel: 0,
            kind,
            active,
            at,
            origin: Origin::Camera,
        }
    }

    /// A merger feeding `Alerts::apply` with the default settings (Motion off).
    struct Rig {
        m: Merger,
        alerts: Alerts,
        settings: settings::Alerts,
        emitted: Vec<Edge>,
        bursts: Vec<u64>,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                m: Merger::default(),
                alerts: Alerts::default(),
                settings: settings::Alerts::default(),
                emitted: Vec::new(),
                bursts: Vec::new(),
            }
        }

        fn take(&mut self, actions: Vec<Action>) {
            for a in actions {
                match a {
                    Action::Emit(key, e) => {
                        self.alerts.apply(&key, "Cam", &e, &self.settings);
                        self.emitted.push(e);
                    }
                    Action::Burst { event, .. } => self.bursts.push(event),
                }
            }
        }

        fn edge(&mut self, mode: Mode, kind: Kind, active: bool, at: i64) {
            let a = self.m.on_edge(K, mode, &edge(kind, active, at), at);
            self.take(a);
        }

        fn verdict(&mut self, event: u64, v: Verdict) {
            let a = self.m.on_verdict(K, event, v);
            self.take(a);
        }

        fn tick(&mut self, now: i64) {
            let a = self.m.tick(now);
            self.take(a);
        }

        fn alerts(&self) -> Vec<&Alert> {
            self.alerts.list().iter().collect()
        }

        /// (kind, active, at, origin) of every edge sent on, excluding Motion.
        fn sent(&self) -> Vec<(Kind, bool, i64, Origin)> {
            self.emitted
                .iter()
                .filter(|e| e.kind != Kind::Motion)
                .map(|e| (e.kind, e.active, e.at, e.origin))
                .collect()
        }
    }

    use Kind::{Animal, Motion, Person, Vehicle};

    fn found(k: &[Kind]) -> Verdict {
        Verdict::Found(k.to_vec())
    }

    #[test]
    fn no_ai_camera_motion_asks_for_a_burst_and_a_person_verdict_alerts() {
        let mut r = Rig::new();
        r.edge(Mode::Nvrlink, Motion, true, 100);
        assert_eq!(r.bursts, vec![1], "burst on the motion start");
        assert!(r.alerts().is_empty(), "motion alone doesn't alert");
        r.verdict(1, found(&[Person]));
        let a = r.alerts();
        assert_eq!(a.len(), 1);
        assert_eq!(
            (a[0].kind, a[0].start),
            (Person, 100),
            "at the motion's start"
        );
        assert_eq!(a[0].origin, Origin::Nvrlink);
        assert_eq!(a[0].end, None, "goes on with the motion");
        r.edge(Mode::Nvrlink, Motion, false, 110);
        assert_eq!(r.alerts()[0].end, Some(110), "ends with the motion");
    }

    #[test]
    fn nvrlink_edges_come_out_of_the_same_on_verdict_call() {
        // The app hands a check's evidence to the alert such an edge opens, in the same
        // frame; that only works while the edge isn't deferred to a later call.
        for mode in [Mode::Nvrlink, Mode::Either] {
            let mut m = Merger::default();
            let acts = m.on_edge(K, mode, &edge(Motion, true, 100), 100);
            let event = acts
                .iter()
                .find_map(|a| match a {
                    Action::Burst { event, .. } => Some(*event),
                    Action::Emit(..) => None,
                })
                .expect("a burst");
            let out = m.on_verdict(K, event, found(&[Person]));
            assert!(
                out.iter().any(|a| matches!(
                    a,
                    Action::Emit(_, e) if e.kind == Person && e.active && e.origin == Origin::Nvrlink
                )),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn a_verdict_of_nothing_leaves_only_the_motion_edge() {
        let mut r = Rig::new();
        r.edge(Mode::Nvrlink, Motion, true, 100);
        r.verdict(1, found(&[]));
        r.edge(Mode::Nvrlink, Motion, false, 110);
        assert!(r.alerts().is_empty());
        assert!(r.sent().is_empty());
        let kinds: Vec<_> = r.emitted.iter().map(|e| (e.kind, e.active)).collect();
        assert_eq!(kinds, vec![(Motion, true), (Motion, false)]);
    }

    #[test]
    fn a_verdict_after_the_motion_ended_sends_start_and_end_together() {
        let mut r = Rig::new();
        r.edge(Mode::Nvrlink, Motion, true, 100);
        r.edge(Mode::Nvrlink, Motion, false, 101);
        r.verdict(1, found(&[Vehicle]));
        assert_eq!(
            r.sent(),
            vec![
                (Vehicle, true, 100, Origin::Nvrlink),
                (Vehicle, false, 101, Origin::Nvrlink)
            ]
        );
        assert_eq!(r.alerts()[0].end, Some(101));
    }

    #[test]
    fn camera_mode_passes_everything_and_asks_for_no_burst() {
        let mut r = Rig::new();
        r.edge(Mode::Camera, Motion, true, 100);
        r.edge(Mode::Camera, Person, true, 101);
        r.tick(120);
        assert!(r.bursts.is_empty());
        let a = r.alerts();
        assert_eq!(
            (a.len(), a[0].kind, a[0].origin),
            (1, Person, Origin::Camera)
        );
    }

    #[test]
    fn nvrlink_mode_drops_the_cameras_ai_kinds() {
        let mut r = Rig::new();
        r.edge(Mode::Nvrlink, Motion, true, 100);
        r.edge(Mode::Nvrlink, Person, true, 100);
        r.edge(Mode::Nvrlink, Person, false, 104);
        assert!(r.alerts().is_empty());
        assert!(r.sent().is_empty());
        // The motion edge still went through.
        assert!(r.emitted.iter().any(|e| e.kind == Motion && e.active));
    }

    #[test]
    fn camera_plus_nvrlink_unions_and_does_not_double_alert() {
        let mut r = Rig::new();
        r.edge(Mode::Either, Motion, true, 100);
        r.edge(Mode::Either, Vehicle, true, 101);
        r.verdict(1, found(&[Person]));
        let kinds: Vec<_> = r.alerts().iter().map(|a| a.kind).collect();
        assert_eq!(kinds.len(), 2);
        assert!(kinds.contains(&Vehicle) && kinds.contains(&Person));

        // Both found the same kind: one start edge, one alert.
        let mut r = Rig::new();
        r.edge(Mode::Either, Motion, true, 100);
        r.edge(Mode::Either, Person, true, 101);
        r.verdict(1, found(&[Person]));
        assert_eq!(r.sent(), vec![(Person, true, 101, Origin::Camera)]);
        assert_eq!(r.alerts().len(), 1);
        // The kind ends only when both are done: the camera's end alone keeps it open...
        r.edge(Mode::Either, Person, false, 105);
        assert_eq!(r.alerts()[0].end, None);
        // ...and the motion's end closes nvrlink's part.
        r.edge(Mode::Either, Motion, false, 106);
        assert_eq!(r.alerts()[0].end, Some(106));
    }

    #[test]
    fn checked_mode_holds_a_camera_kind_until_the_verdict_confirms_it() {
        let mut r = Rig::new();
        r.edge(Mode::Both, Motion, true, 100);
        r.edge(Mode::Both, Person, true, 101);
        assert!(r.alerts().is_empty(), "held until the verdict");
        r.verdict(1, found(&[Person]));
        let a = r.alerts();
        assert_eq!((a.len(), a[0].start, a[0].origin), (1, 101, Origin::Both));
    }

    #[test]
    fn checked_mode_drops_a_camera_kind_nvrlink_did_not_find() {
        let mut r = Rig::new();
        r.edge(Mode::Both, Motion, true, 100);
        r.edge(Mode::Both, Person, true, 101);
        r.verdict(1, found(&[]));
        assert!(r.alerts().is_empty());
        // nvrlink's own kinds don't alert in this mode, and a kind it didn't find stays out.
        r.verdict(1, found(&[Vehicle]));
        r.edge(Mode::Both, Person, false, 120);
        assert!(r.sent().is_empty());
    }

    #[test]
    fn checked_mode_accepts_a_late_camera_kind_after_a_matching_verdict() {
        let mut r = Rig::new();
        r.edge(Mode::Both, Motion, true, 100);
        r.verdict(1, found(&[Person]));
        assert!(r.alerts().is_empty(), "no camera kind yet");
        r.edge(Mode::Both, Person, true, 120);
        let a = r.alerts();
        assert_eq!((a.len(), a[0].start, a[0].origin), (1, 120, Origin::Both));
        // A kind the verdict didn't have stays out.
        r.edge(Mode::Both, Animal, true, 121);
        assert_eq!(r.alerts().len(), 1);
    }

    #[test]
    fn checked_mode_fails_open_when_the_detector_cannot_check() {
        let mut r = Rig::new();
        r.edge(Mode::Both, Motion, true, 100);
        r.edge(Mode::Both, Person, true, 101);
        r.verdict(1, Verdict::Failed);
        let a = r.alerts();
        assert_eq!(
            (a.len(), a[0].origin),
            (1, Origin::Camera),
            "camera label passes"
        );
        // Later camera kinds pass too.
        r.edge(Mode::Both, Vehicle, true, 110);
        assert_eq!(r.alerts().len(), 2);
    }

    #[test]
    fn checked_mode_fails_open_when_no_verdict_comes_by_the_end() {
        let mut r = Rig::new();
        r.edge(Mode::Both, Motion, true, 100);
        r.edge(Mode::Both, Person, true, 101);
        r.edge(Mode::Both, Person, false, 105);
        r.edge(Mode::Both, Motion, false, 106);
        assert!(r.alerts().is_empty());
        r.tick(131);
        assert!(r.alerts().is_empty(), "the event is still open until 132");
        r.tick(132);
        assert_eq!(
            r.sent(),
            vec![
                (Person, true, 101, Origin::Camera),
                (Person, false, 105, Origin::Camera)
            ]
        );
    }

    #[test]
    fn a_held_kinds_end_is_kept_for_the_verdict() {
        let mut r = Rig::new();
        r.edge(Mode::Both, Motion, true, 100);
        r.edge(Mode::Both, Person, true, 101);
        r.edge(Mode::Both, Person, false, 104);
        r.verdict(1, found(&[Person]));
        assert_eq!(
            r.sent(),
            vec![
                (Person, true, 101, Origin::Both),
                (Person, false, 104, Origin::Both)
            ]
        );
    }

    #[test]
    fn rechecks_every_10_s_at_most_6_bursts_while_nothing_is_found() {
        let mut r = Rig::new();
        r.edge(Mode::Nvrlink, Motion, true, 100);
        let mut at = vec![100];
        // Each burst is answered with "nothing" the next second.
        for now in 101..=300 {
            if r.m.cams[K].event.as_ref().unwrap().inflight.is_some() {
                r.verdict(1, found(&[]));
            }
            let before = r.bursts.len();
            r.tick(now);
            if r.bursts.len() > before {
                at.push(now);
            }
        }
        assert_eq!(
            at,
            vec![100, 110, 120, 130, 140, 150],
            "every 10 s, 6 in all"
        );
        assert_eq!(r.bursts, vec![1; 6], "all for the same event");
    }

    #[test]
    fn rechecks_stop_when_something_is_found_or_the_motion_ends() {
        let mut r = Rig::new();
        r.edge(Mode::Nvrlink, Motion, true, 100);
        r.verdict(1, found(&[Person]));
        r.tick(115);
        assert_eq!(r.bursts.len(), 1, "found: no more bursts");

        let mut r = Rig::new();
        r.edge(Mode::Nvrlink, Motion, true, 100);
        r.verdict(1, found(&[]));
        r.edge(Mode::Nvrlink, Motion, false, 105);
        r.tick(115);
        assert_eq!(r.bursts.len(), 1, "motion over: no more bursts");
    }

    #[test]
    fn a_lost_burst_does_not_block_rechecks_forever() {
        let mut r = Rig::new();
        r.edge(Mode::Nvrlink, Motion, true, 100);
        r.tick(110);
        r.tick(119);
        assert_eq!(r.bursts.len(), 1, "still waiting for the first verdict");
        r.tick(120);
        assert_eq!(r.bursts.len(), 2, "no verdict after 20 s: ask again");
    }

    #[test]
    fn the_mode_is_fixed_for_the_life_of_an_event() {
        let mut r = Rig::new();
        r.edge(Mode::Camera, Motion, true, 100);
        // The user switches this camera to nvrlink mid-event: the event keeps Camera.
        r.edge(Mode::Nvrlink, Person, true, 105);
        assert_eq!(r.alerts().len(), 1);
        assert!(r.bursts.is_empty());
        r.edge(Mode::Nvrlink, Person, false, 108);
        r.edge(Mode::Nvrlink, Motion, false, 109);
        // The event closes at max(109, 100 + 30) + 2 = 132.
        r.tick(131);
        r.edge(Mode::Nvrlink, Motion, true, 131);
        assert!(r.bursts.is_empty(), "same event at 131");
        r.edge(Mode::Nvrlink, Motion, false, 131);
        r.tick(163);
        r.edge(Mode::Nvrlink, Motion, true, 170);
        assert_eq!(r.bursts.len(), 1, "a new event uses the new mode");
    }

    #[test]
    fn a_verdict_for_a_closed_event_is_ignored() {
        let mut r = Rig::new();
        r.edge(Mode::Nvrlink, Motion, true, 100);
        r.edge(Mode::Nvrlink, Motion, false, 101);
        r.tick(140); // closed
        r.verdict(1, found(&[Person]));
        assert!(r.alerts().is_empty());
        // And one for an unknown camera or id.
        assert!(r.m.on_verdict("nope", 1, found(&[Person])).is_empty());
        r.edge(Mode::Nvrlink, Motion, true, 200);
        r.verdict(1, found(&[Person]));
        assert!(r.alerts().is_empty(), "old id");
    }

    #[test]
    fn closing_an_event_ends_kinds_nvrlink_still_holds() {
        // An event opened by an AI start has no motion end to close nvrlink's kinds.
        let mut r = Rig::new();
        r.edge(Mode::Either, Vehicle, true, 100);
        r.verdict(1, found(&[Person]));
        r.edge(Mode::Either, Vehicle, false, 105);
        assert_eq!(r.alerts().len(), 2);
        r.tick(132);
        let person = r.alerts().into_iter().find(|a| a.kind == Person).unwrap();
        assert_eq!(person.end, Some(132));
    }

    #[test]
    fn forgetting_a_device_drops_its_state() {
        let mut r = Rig::new();
        r.edge(Mode::Nvrlink, Motion, true, 100);
        r.m.forget("192.0.2.10:9000/");
        assert!(r.m.cams.is_empty());
    }

    // --- always watch

    impl Rig {
        fn watch(&mut self, mode: Mode, active: bool, at: i64) {
            let a = self.m.on_watch(K, 0, mode, active, at);
            self.take(a);
        }
    }

    #[test]
    fn a_watch_start_asks_for_a_burst_and_sends_no_motion_edge() {
        let mut r = Rig::new();
        r.watch(Mode::Nvrlink, true, 100);
        assert_eq!(r.bursts, vec![1]);
        assert!(r.emitted.is_empty(), "no Motion edge, no alert yet");
        r.verdict(1, found(&[Person]));
        assert_eq!(r.sent(), vec![(Person, true, 100, Origin::Nvrlink)]);
        assert!(r.emitted.iter().all(|e| e.kind != Motion));
    }

    #[test]
    fn a_watch_keeps_the_event_open_and_rechecks_until_something_is_found() {
        let mut r = Rig::new();
        r.watch(Mode::Nvrlink, true, 100);
        r.verdict(1, found(&[]));
        for now in 101..140 {
            r.tick(now);
        }
        assert!(
            r.bursts.len() >= 2,
            "rechecks while the watch sees movement"
        );
        assert!(r.m.has_events());
        r.verdict(r.bursts[r.bursts.len() - 1], found(&[Vehicle]));
        let n = r.bursts.len();
        for now in 140..160 {
            r.tick(now);
        }
        assert_eq!(r.bursts.len(), n, "no more once something was found");
    }

    #[test]
    fn the_end_of_a_watch_closes_nvrlinks_alert_and_the_event() {
        let mut r = Rig::new();
        r.watch(Mode::Nvrlink, true, 100);
        r.verdict(1, found(&[Person]));
        assert_eq!(r.alerts()[0].end, None);
        r.watch(Mode::Nvrlink, false, 110);
        assert_eq!(r.alerts()[0].end, Some(110));
        for now in 111..200 {
            r.tick(now);
        }
        assert!(!r.m.has_events(), "the event closed after its tail");
    }

    #[test]
    fn a_watch_and_the_cameras_motion_share_one_event() {
        let mut r = Rig::new();
        r.watch(Mode::Nvrlink, true, 100);
        r.edge(Mode::Nvrlink, Motion, true, 102);
        assert_eq!(r.bursts, vec![1], "the motion joins the watch's event");
        r.verdict(1, found(&[Person]));
        // The camera's motion ends but the watch still sees movement: the alert goes on.
        r.edge(Mode::Nvrlink, Motion, false, 105);
        assert_eq!(
            r.alerts().iter().find(|a| a.kind == Person).unwrap().end,
            None
        );
        r.watch(Mode::Nvrlink, false, 108);
        assert_eq!(
            r.alerts().iter().find(|a| a.kind == Person).unwrap().end,
            Some(108)
        );
    }

    #[test]
    fn a_watch_is_ignored_for_camera_and_both_modes() {
        for mode in [Mode::Camera, Mode::Both] {
            let mut r = Rig::new();
            r.watch(mode, true, 100);
            assert!(r.bursts.is_empty() && r.emitted.is_empty() && !r.m.has_events());
        }
    }

    #[test]
    fn a_watch_end_closes_the_event_even_while_the_mode_reads_camera() {
        let mut r = Rig::new();
        r.watch(Mode::Nvrlink, true, 100);
        r.verdict(1, found(&[Person]));
        r.watch(Mode::Camera, false, 110);
        assert_eq!(r.alerts()[0].end, Some(110));
        for now in 111..200 {
            r.tick(now);
        }
        assert!(!r.m.has_events(), "the event closed after its tail");
    }
}
