//! What a pan/tilt camera does by itself: the guard point it returns to, the patrols set up
//! in it, following what moves, and calibrating its motors.
//!
//! Offered when the camera's support list says it has them (the rules and the messages are
//! reolink_aio's) and it then reports them. Reading, and changes that turn nothing, go through
//! a queue of their own here, so they never hold up the Stop of a move. What turns the camera
//! goes through the queue in [`crate::ptz`], in order with the moves.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bc::bc::model as msg;
use bc::bc::xml::Support;
use bc::bc::xml_edit;
use bc::bc_protocol::Error;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::pipeline::{self, LiveOpts, Repaint};
use crate::ptz::Turn;

/// How long the camera may take to answer.
const REPLY: Duration = Duration::from_secs(8);
/// How often to look again while the menu is open.
const LOOK_EVERY: Duration = Duration::from_secs(5);
/// How long a camera gets before it is asked what a command did, as in reolink_aio.
const SETTLE: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 1000 });
/// When to look whether a patrol started or stopped: after the last look, in [`SETTLE`]s.
const PATROL_LOOKS: [u32; 4] = [1, 1, 2, 3];
/// The seconds to pick from for the return to the guard point.
pub const WAITS: std::ops::RangeInclusive<u32> = 10..=300;

/// The position a camera returns to when it is left alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Guard {
    pub on: bool,
    /// Seconds until it returns.
    pub wait: u32,
    /// Whether a position is saved. None: it doesn't tell.
    pub saved: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Patrol {
    pub id: u32,
    pub name: String,
    /// None: the camera doesn't tell.
    pub running: Option<bool>,
}

/// What the camera reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    pub guard: Option<Guard>,
    pub patrols: Vec<Patrol>,
    /// Whether it follows what moves.
    pub tracking: Option<bool>,
    /// It can calibrate its motors.
    pub calibrates: bool,
}

impl Seen {
    /// There is something to show.
    fn any(&self) -> bool {
        self.guard.is_some()
            || !self.patrols.is_empty()
            || self.tracking.is_some()
            || self.calibrates
    }
}

/// What the support list says a camera has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Has {
    guard: bool,
    patrols: bool,
    tracking: bool,
    calibrates: bool,
}

impl Has {
    /// The rules are reolink_aio's. All but tracking are for cameras that turn.
    fn new(support: &Support, channel: u8) -> Self {
        let mut has = Self::default();
        let items = support.items.iter();
        for i in items.filter(|i| i.chn_id == u32::from(channel)) {
            let bit = |v: Option<u32>, n: u32| v.is_some_and(|v| v >> n & 1 == 1);
            if !matches!(i.ptz_type, Some(2 | 3 | 5 | 6 | 7)) {
                continue;
            }
            has.guard |= bit(i.ptz_control, 2);
            has.calibrates |= bit(i.ptz_control, 3);
            has.patrols |= i.ptz_preset.is_some_and(|p| p > 0);
            has.tracking |= bit(i.ai_type, 7);
        }
        has
    }
}

fn number(xml: &str, path: &str) -> Option<u32> {
    xml_edit::get(xml, path)?.parse().ok()
}

fn guard(xml: &str) -> Option<Guard> {
    let value = |name| number(xml, &xml_edit::locate(xml, name)?);
    Some(Guard {
        on: value("benable")? == 1,
        wait: value("timeout")?,
        saved: value("bexistPos").map(|v| v == 1),
    })
}

/// The patrols that are set up: a camera also lists its empty places.
fn patrols(xml: &str) -> Vec<Patrol> {
    let Some(first) = xml_edit::locate(xml, "cruiseList/cruise") else {
        return Vec::new();
    };
    (0..xml_edit::count(xml, &first))
        .filter_map(|n| {
            let value = |name: &str| format!("{first}[{n}]/{name}");
            let running = number(xml, &value("cruising")).map(|v| v == 1);
            let id = number(xml, &value("patrolId"))?;
            let used = number(xml, &value("enable")) == Some(1) || running == Some(true);
            let name = xml_edit::get(xml, &value("name")).filter(|n| !n.is_empty());
            used.then(|| Patrol {
                id,
                name: name.unwrap_or_else(|| format!("Patrol {id}")),
                running,
            })
        })
        .collect()
}

/// Where the camera is.
#[derive(Clone)]
pub enum Source {
    Camera(LiveOpts),
    Sample(Arc<Mutex<Sample>>),
}

impl Source {
    /// What the camera has, and whether this login may only look.
    async fn has(&self) -> anyhow::Result<(Has, bool)> {
        let o = match self {
            Source::Camera(o) => o,
            Source::Sample(s) => {
                let all = Has {
                    guard: true,
                    patrols: true,
                    tracking: true,
                    calibrates: true,
                };
                return Ok((all, s.lock().unwrap().viewer));
            }
        };
        let cam = pipeline::connect(o).await?;
        let support = tokio::time::timeout(REPLY, cam.get_support()).await??;
        let has = Has::new(&support, o.channel);
        if has == Has::default() {
            return Ok((has, false));
        }
        // Without an answer the camera decides.
        let info = tokio::time::timeout(REPLY, cam.get_abilityinfo()).await;
        let viewer = matches!(info, Ok(Ok(i)) if crate::lens::only_looks(&i, o.channel));
        Ok((has, viewer))
    }

    async fn read(&self, id: u32) -> anyhow::Result<String> {
        match self {
            Source::Camera(o) => Ok(pipeline::connect(o).await?.read_setting(id).await?),
            Source::Sample(_) => unreachable!("read from its fields"),
        }
    }

    async fn guard(&self) -> anyhow::Result<Option<Guard>> {
        if let Source::Sample(s) = self {
            return Ok(Some(s.lock().unwrap().guard));
        }
        Ok(guard(&self.read(msg::MSG_ID_GET_PTZ_GUARD).await?))
    }

    async fn patrols(&self) -> anyhow::Result<Vec<Patrol>> {
        if let Source::Sample(s) = self {
            return Ok(s.lock().unwrap().patrols.clone());
        }
        Ok(patrols(&self.read(msg::MSG_ID_GET_PTZ_PATROL).await?))
    }

    async fn tracking(&self) -> anyhow::Result<Option<bool>> {
        if let Source::Sample(s) = self {
            return Ok(Some(s.lock().unwrap().tracking));
        }
        let xml = self.read(msg::MSG_ID_GET_AI_CFG).await?;
        Ok(number(&xml, TRACKING).map(|v| v == 1))
    }

    /// Carry out a change, and return what the camera reports then, where it does.
    async fn change(&self, change: Change) -> anyhow::Result<Changed> {
        let o = match self {
            Source::Camera(o) => o,
            Source::Sample(s) => return s.lock().unwrap().change(change),
        };
        let cam = pipeline::connect(o).await?;
        Ok(match change {
            Change::GuardOn(on) => {
                Changed::Guard(guard(&cam.change_ptz_guard(Some(on), None).await?))
            }
            Change::GuardWait(wait) => {
                Changed::Guard(guard(&cam.change_ptz_guard(None, Some(wait)).await?))
            }
            Change::SaveGuard => {
                cam.save_ptz_guard().await?;
                Changed::Saved
            }
            Change::Tracking(on) => {
                let edit = [(TRACKING, u8::from(on).to_string())];
                let (get, set) = (msg::MSG_ID_GET_AI_CFG, msg::MSG_ID_SET_AI_CFG);
                let now = cam.change_setting(get, set, &edit).await?;
                Changed::Tracking(number(&now, TRACKING).map(|v| v == 1))
            }
        })
    }
}

const TRACKING: &str = "AiCfg/smartTrack";

/// A change that turns nothing.
#[derive(Clone, Copy, Debug)]
pub enum Change {
    GuardOn(bool),
    GuardWait(u32),
    SaveGuard,
    Tracking(bool),
}

impl Change {
    fn what(self) -> &'static str {
        match self {
            Change::GuardOn(_) | Change::GuardWait(_) => "Changing the guard point",
            Change::SaveGuard => "Saving the guard point",
            Change::Tracking(_) => "Changing auto-tracking",
        }
    }
}

enum Changed {
    Guard(Option<Guard>),
    Tracking(Option<bool>),
    Saved,
}

/// An error in words. No answer to a command doesn't mean that nothing was done.
pub fn why(e: &anyhow::Error) -> String {
    match e.downcast_ref::<Error>() {
        Some(Error::Timeout(_)) => "the camera didn't answer; it may have done it".into(),
        Some(Error::CameraServiceUnavailable { code, .. }) => {
            format!("the camera refused it (code {code})")
        }
        _ => format!("{e:#}"),
    }
}

enum Ask {
    /// Look again, after this long.
    Look(Duration),
    Change(Change),
    /// See that the patrol `id` started, or stopped.
    Patrol {
        id: u32,
        start: bool,
        moves: u64,
    },
}

#[derive(Default)]
struct State {
    /// None until the camera answered.
    has: Option<Has>,
    viewer: bool,
    seen: Seen,
    /// The last look failed: what is shown may be old.
    stale: bool,
    /// Requests under way.
    busy: usize,
    error: Option<String>,
    /// What was done last, and when.
    done: Option<(&'static str, Instant)>,
}

/// What one camera does by itself.
#[derive(Clone)]
pub struct Auto {
    tx: UnboundedSender<Ask>,
    state: Arc<Mutex<State>>,
    /// Commands that turn the camera, counted: after another one, a patrol that doesn't run
    /// is nothing to report.
    moves: Arc<AtomicU64>,
    looked: Instant,
}

impl Auto {
    pub fn start(rt: &tokio::runtime::Handle, repaint: Repaint, source: Source) -> Self {
        let (tx, rx) = unbounded_channel();
        let state = Arc::<Mutex<State>>::default();
        let moves = Arc::<AtomicU64>::default();
        rt.spawn(run(source, rx, state.clone(), moves.clone(), repaint));
        Self {
            tx,
            state,
            moves,
            looked: Instant::now(),
        }
    }

    pub fn seen(&self) -> Seen {
        self.state.lock().unwrap().seen.clone()
    }

    /// This login may only look.
    pub fn view_only(&self) -> bool {
        self.state.lock().unwrap().viewer
    }

    /// There is something to show to a login that may only look.
    pub fn to_look_at(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.viewer && s.seen.any()
    }

    pub fn stale(&self) -> bool {
        self.state.lock().unwrap().stale
    }

    pub fn busy(&self) -> bool {
        self.state.lock().unwrap().busy > 0
    }

    pub fn error(&self) -> Option<String> {
        self.state.lock().unwrap().error.clone()
    }

    pub fn done(&self) -> Option<(&'static str, Instant)> {
        self.state.lock().unwrap().done
    }

    /// Call while the menu is open: looks again every few seconds.
    pub fn keep_looking(&mut self, just_opened: bool) {
        if just_opened || self.looked.elapsed() >= LOOK_EVERY {
            self.looked = Instant::now();
            let _ = self.tx.send(Ask::Look(Duration::ZERO));
        }
    }

    pub fn change(&self, change: Change) {
        self.begin();
        let _ = self.tx.send(Ask::Change(change));
    }

    /// A request is under way: what the last one came to is over.
    fn begin(&self) {
        let mut s = self.state.lock().unwrap();
        s.busy += 1;
        s.error = None;
        s.done = None;
    }

    /// `turn` is about to be sent. Returns its number, for [`Self::turned`].
    pub fn turning(&self, turn: &Turn) -> u64 {
        if turn.asked_here() {
            self.begin();
        }
        self.moves.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// How sending `turn` went.
    pub fn turned(&self, turn: &Turn, number: u64, result: &Result<(), String>) {
        let mut s = self.state.lock().unwrap();
        if turn.asked_here() {
            if let Err(e) = result {
                s.error = Some(format!("{}: {e}", turn.what()));
            } else if let Turn::Patrol { id, start } = *turn {
                // Under way until it is seen.
                let moves = number;
                let _ = self.tx.send(Ask::Patrol { id, start, moves });
                return;
            } else if matches!(turn, Turn::Calibrate) {
                s.done = Some(("Calibrating", Instant::now()));
            }
            s.busy -= 1;
        }
        // What a move does to a patrol is the camera's business: see what it says.
        if !s.seen.patrols.is_empty() {
            let _ = self.tx.send(Ask::Look(SETTLE));
        }
    }
}

async fn run(
    source: Source,
    mut rx: UnboundedReceiver<Ask>,
    state: Arc<Mutex<State>>,
    moves: Arc<AtomicU64>,
    repaint: Repaint,
) {
    look(&source, &state).await;
    repaint();
    while let Some(ask) = rx.recv().await {
        match ask {
            // Something newer is waiting.
            Ask::Look(_) if !rx.is_empty() => continue,
            Ask::Look(after) => {
                tokio::time::sleep(after).await;
                look(&source, &state).await;
            }
            Ask::Change(change) => {
                let result = source.change(change).await;
                let failed = result.is_err();
                {
                    let mut s = state.lock().unwrap();
                    match result {
                        Ok(Changed::Guard(g)) => s.seen.guard = g,
                        Ok(Changed::Tracking(t)) => s.seen.tracking = t,
                        Ok(Changed::Saved) => s.done = Some(("Saved", Instant::now())),
                        Err(e) => {
                            log::warn!("{}: {e:#}", change.what());
                            s.error = Some(format!("{}: {}", change.what(), why(&e)));
                        }
                    }
                    s.busy -= 1;
                }
                repaint();
                // Show what it has now, whatever came of it.
                if failed || matches!(change, Change::SaveGuard) {
                    look(&source, &state).await;
                }
            }
            Ask::Patrol {
                id,
                start,
                moves: number,
            } => {
                let current = || moves.load(Ordering::Relaxed) == number;
                let error = follow_patrol(&source, &state, id, start, &current, &repaint).await;
                let mut s = state.lock().unwrap();
                s.error = error.or(s.error.take());
                s.busy -= 1;
            }
        }
        repaint();
    }
}

/// Look until the patrol `id` runs, or doesn't any more. Returns what is wrong if that
/// doesn't come, unless the camera was sent elsewhere meanwhile (`current` is false).
async fn follow_patrol(
    source: &Source,
    state: &Mutex<State>,
    id: u32,
    start: bool,
    current: &impl Fn() -> bool,
    repaint: &Repaint,
) -> Option<String> {
    let mut wrong = None;
    for wait in PATROL_LOOKS {
        tokio::time::sleep(SETTLE * wait).await;
        let now = source.patrols().await;
        if !current() {
            // That move has a look of its own.
            return None;
        }
        match now {
            Ok(list) => {
                let running = list.iter().find(|p| p.id == id).map(|p| p.running);
                state.lock().unwrap().seen.patrols = list;
                repaint();
                wrong = match running {
                    // It doesn't tell, and took the command.
                    Some(None) => return None,
                    Some(Some(r)) if r == start => return None,
                    None if !start => return None,
                    _ if start => Some("The camera says that the patrol isn't running".into()),
                    _ => Some("The camera says that the patrol is still running".into()),
                };
            }
            Err(e) => wrong = Some(format!("Checking the patrol: {}", why(&e))),
        }
    }
    wrong
}

/// Read everything the camera has. What can't be read keeps its last value.
async fn look(source: &Source, state: &Mutex<State>) {
    let known = state.lock().unwrap().has;
    let has = match known {
        Some(has) => has,
        None => match source.has().await {
            Ok((has, viewer)) => {
                let mut s = state.lock().unwrap();
                s.has = Some(has);
                s.viewer = viewer;
                s.seen.calibrates = has.calibrates;
                has
            }
            Err(e) => {
                log::debug!("what a camera does by itself: {e:#}");
                return;
            }
        },
    };
    // Old is only what was shown before: a part that never answered isn't shown.
    let mut stale = false;
    let failed = |e: anyhow::Error| log::debug!("what a camera does by itself: {e:#}");
    if has.guard {
        let answer = source.guard().await;
        let seen = &mut state.lock().unwrap().seen;
        match answer {
            Ok(g) => seen.guard = g,
            Err(e) => {
                failed(e);
                stale |= seen.guard.is_some();
            }
        }
    }
    if has.patrols {
        let answer = source.patrols().await;
        let seen = &mut state.lock().unwrap().seen;
        match answer {
            Ok(p) => seen.patrols = p,
            Err(e) => {
                failed(e);
                stale |= !seen.patrols.is_empty();
            }
        }
    }
    if has.tracking {
        let answer = source.tracking().await;
        let seen = &mut state.lock().unwrap().seen;
        match answer {
            Ok(t) => seen.tracking = t,
            Err(e) => {
                failed(e);
                stale |= seen.tracking.is_some();
            }
        }
    }
    state.lock().unwrap().stale = stale;
}

/// An imaginary pan/tilt camera (screenshots and tests). Any move ends its patrol.
pub struct Sample {
    pub viewer: bool,
    refuses: bool,
    pub presets: Vec<(u8, String)>,
    guard: Guard,
    patrols: Vec<Patrol>,
    tracking: bool,
}

impl Sample {
    pub fn new(viewer: bool, refuses: bool) -> Self {
        let patrol = |id, name: &str| Patrol {
            id,
            name: name.into(),
            running: Some(false),
        };
        Self {
            viewer,
            refuses,
            presets: vec![(1, "Gate".into()), (2, "Front door".into())],
            guard: Guard {
                on: false,
                wait: 60,
                saved: Some(true),
            },
            patrols: vec![patrol(1, "Round the yard"), patrol(2, "Night")],
            tracking: false,
        }
    }

    pub fn allow(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.refuses, "the camera refused it");
        Ok(())
    }

    fn change(&mut self, change: Change) -> anyhow::Result<Changed> {
        log::debug!("imaginary camera: {change:?}");
        self.allow()?;
        match change {
            Change::GuardOn(on) => self.guard.on = on,
            Change::GuardWait(wait) => self.guard.wait = wait,
            Change::SaveGuard => {
                self.guard.saved = Some(true);
                return Ok(Changed::Saved);
            }
            Change::Tracking(on) => {
                self.tracking = on;
                return Ok(Changed::Tracking(Some(on)));
            }
        }
        Ok(Changed::Guard(Some(self.guard)))
    }

    pub fn turn(&mut self, turn: &Turn) -> anyhow::Result<()> {
        log::debug!("imaginary camera: {turn:?}");
        self.allow()?;
        if matches!(turn, Turn::Stop) {
            return Ok(());
        }
        for p in &mut self.patrols {
            p.running = Some(matches!(*turn, Turn::Patrol { id, start: true } if id == p.id));
        }
        Ok(())
    }
}

/// The imaginary camera, with `NVRLINK_FAKE_PTZ=1`, or `refuses` for one that takes nothing
/// (for a test clip only). `NVRLINK_FAKE_VIEWER=1`: signed in as a user who may only look.
pub fn fake() -> Option<Source> {
    let refuses = match std::env::var("NVRLINK_FAKE_PTZ").ok()?.as_str() {
        "1" => false,
        "refuses" => true,
        _ => return None,
    };
    let viewer = std::env::var("NVRLINK_FAKE_VIEWER").is_ok_and(|v| v == "1");
    Some(Source::Sample(Arc::new(Mutex::new(Sample::new(
        viewer, refuses,
    )))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bc::bc::xml::SupportItem;

    fn auto(viewer: bool, refuses: bool) -> (Auto, Arc<Mutex<Sample>>) {
        let sample = Arc::new(Mutex::new(Sample::new(viewer, refuses)));
        let rt = tokio::runtime::Handle::current();
        let source = Source::Sample(sample.clone());
        (Auto::start(&rt, Arc::new(|| {}), source), sample)
    }

    async fn until(a: &Auto, what: impl Fn(&Auto) -> bool) {
        for _ in 0..4000 {
            if what(a) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("it never came to that");
    }

    #[test]
    fn a_camera_has_what_its_support_list_says() {
        let item = |chn_id, ptz_type, ptz_control, ptz_preset, ai_type| SupportItem {
            chn_id,
            ptz_type: Some(ptz_type),
            ptz_control: Some(ptz_control),
            ptz_preset: Some(ptz_preset),
            ai_type: Some(ai_type),
            ..Default::default()
        };
        let s = Support {
            items: vec![
                item(0, 2, 0b1100, 1, 1 << 7),
                item(1, 3, 0b100, 0, 0),
                // Zoom only, and fixed, whatever else is listed.
                item(2, 1, 0b1100, 1, 1 << 7),
                item(3, 0, 0b1100, 1, 1 << 7),
            ],
            ..Default::default()
        };
        let all = Has {
            guard: true,
            patrols: true,
            tracking: true,
            calibrates: true,
        };
        let only_guard = Has {
            guard: true,
            ..Default::default()
        };
        let has: Vec<Has> = (0..5).map(|c| Has::new(&s, c)).collect();
        let none = Has::default();
        assert_eq!(has, [all, only_guard, none, none, none]);
    }

    #[test]
    fn the_guard_point_is_read() {
        let xml = "<body>\n<PtzGuard version=\"1.1\">\n<channelId>0</channelId>\n\
            <benable>1</benable>\n<bexistPos>0</bexistPos>\n<timeout>90</timeout>\n\
            </PtzGuard>\n</body>";
        let want = Guard {
            on: true,
            wait: 90,
            saved: Some(false),
        };
        assert_eq!(guard(xml), Some(want));
        let untold = xml.replace("<bexistPos>0</bexistPos>\n", "");
        assert_eq!(guard(&untold).unwrap().saved, None);
        // No guess where the camera reports no time.
        assert_eq!(guard(&xml.replace("timeout", "other")), None);
    }

    #[test]
    fn only_patrols_that_are_set_up_are_listed() {
        let cruise = |id: u32, enable: u32, rest: &str| {
            format!("<cruise><patrolId>{id}</patrolId><enable>{enable}</enable>{rest}</cruise>")
        };
        let xml = format!(
            "<body><PtzCruise><cruiseList>{}{}{}{}</cruiseList></PtzCruise></body>",
            cruise(1, 1, "<cruising>1</cruising><name>Yard</name>"),
            cruise(2, 0, "<cruising>0</cruising><name>Empty</name>"),
            cruise(3, 1, "<cruising>0</cruising><name></name>"),
            cruise(4, 1, ""),
        );
        let patrol = |id, name: &str, running| Patrol {
            id,
            name: name.into(),
            running,
        };
        let want = [
            patrol(1, "Yard", Some(true)),
            patrol(3, "Patrol 3", Some(false)),
            patrol(4, "Patrol 4", None),
        ];
        assert_eq!(patrols(&xml), want);
        assert_eq!(patrols("<body><PtzCruise/></body>"), []);
    }

    #[tokio::test]
    async fn changes_show_what_the_camera_has_then() {
        let (a, _) = auto(false, false);
        until(&a, |a| a.seen().guard.is_some()).await;
        a.change(Change::GuardOn(true));
        a.change(Change::GuardWait(30));
        a.change(Change::Tracking(true));
        assert!(a.busy());
        until(&a, |a| !a.busy()).await;
        let seen = a.seen();
        let g = seen.guard.unwrap();
        assert!(g.on && g.wait == 30);
        assert_eq!(seen.tracking, Some(true));
        assert_eq!(a.error(), None);
        a.change(Change::SaveGuard);
        until(&a, |a| a.done().is_some()).await;
    }

    #[tokio::test]
    async fn a_refusal_is_shown_and_nothing_changes() {
        let (a, _) = auto(false, true);
        until(&a, |a| a.seen().guard.is_some()).await;
        a.change(Change::GuardOn(true));
        until(&a, |a| !a.busy()).await;
        let error = a.error().unwrap();
        assert!(error.contains("refused"), "{error}");
        assert!(!a.seen().guard.unwrap().on);
        // The next request starts afresh.
        a.change(Change::SaveGuard);
        assert_eq!(a.error(), None);
        until(&a, |a| !a.busy()).await;
        assert!(a.done().is_none() && a.error().is_some());
    }

    #[tokio::test]
    async fn a_patrol_that_does_not_start_is_reported() {
        let (a, _) = auto(false, false);
        until(&a, |a| !a.seen().patrols.is_empty()).await;
        let turn = Turn::Patrol { id: 1, start: true };
        // It took the command and did nothing.
        let number = a.turning(&turn);
        a.turned(&turn, number, &Ok(()));
        until(&a, |a| !a.busy()).await;
        assert!(a.error().unwrap().contains("isn't running"));
        // Sent elsewhere meanwhile: then it needn't run.
        let number = a.turning(&turn);
        a.turned(&turn, number, &Ok(()));
        a.turning(&Turn::Goto(1));
        until(&a, |a| !a.busy()).await;
        assert_eq!(a.error(), None);
    }

    #[tokio::test]
    async fn the_menu_shows_a_patrol_started_elsewhere() {
        let (mut a, sample) = auto(false, false);
        until(&a, |a| !a.seen().patrols.is_empty()).await;
        sample.lock().unwrap().patrols[1].running = Some(true);
        a.keep_looking(true);
        until(&a, |a| a.seen().patrols[1].running == Some(true)).await;
    }

    #[tokio::test]
    async fn a_login_that_may_only_look_is_told() {
        let (a, _) = auto(true, false);
        until(&a, Auto::to_look_at).await;
        assert!(a.view_only());
    }
}
