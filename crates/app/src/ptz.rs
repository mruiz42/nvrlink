//! Pan/tilt of the camera shown alone: whether it can, its presets, and the commands.
//!
//! Commands go through one queue per camera, in order (a Stop can't overtake the move it
//! ends). Holding a direction sends one move; letting go sends Stop.
//!
//! The pad shows only when the camera says it can pan and tilt (the `control_rw` PTZ
//! ability for its channel) or, on a single camera, already has presets. An NVR answers
//! the preset query for its fixed cameras too, and a dead pad would take the arrow keys
//! away from paging, so on a recorder only an ability entry naming the channel counts.
//!
//! What else turns the camera (its guard point, a patrol, calibrating) goes through the same
//! queue; the rest of what it does by itself is in [`crate::guard`].

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bc::bc_protocol::{BcCamera, Direction};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::guard::{Auto, Change, Source};
use crate::layout::ChannelKey;
use crate::pipeline::{self, LiveOpts, Repaint};

/// Default speed, on the camera's scale (1–64).
pub const DEFAULT_SPEED: f32 = 32.0;

/// How long the camera may take to answer. Commands wait for the ones before them, and a
/// Stop must get its turn soon.
const REPLY: Duration = Duration::from_secs(8);
const MOVE_REPLY: Duration = Duration::from_secs(3);

/// A command that turns the camera.
#[derive(Clone, Copy, Debug)]
pub enum Turn {
    Move(Direction, f32),
    Stop,
    Goto(u8),
    /// To the guard point.
    Guard,
    /// Start or stop a patrol set up in the camera.
    Patrol {
        id: u32,
        start: bool,
    },
    Calibrate,
}

impl Turn {
    /// One of those in [`crate::guard`], which shows how it went.
    pub fn asked_here(&self) -> bool {
        matches!(self, Turn::Guard | Turn::Patrol { .. } | Turn::Calibrate)
    }

    pub fn what(&self) -> &'static str {
        match self {
            Turn::Move(..) | Turn::Stop | Turn::Goto(_) => "Moving",
            Turn::Guard => "Going to the guard point",
            Turn::Patrol { start: true, .. } => "Starting the patrol",
            Turn::Patrol { start: false, .. } => "Stopping the patrol",
            Turn::Calibrate => "Calibrating",
        }
    }
}

enum Cmd {
    /// With its number (see [`Auto::turning`]).
    Turn(Turn, u64),
    Save(String),
}

/// What is asked about first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Question {
    SaveGuard,
    Calibrate,
}

#[derive(Default)]
struct State {
    /// None until the camera answered: whether it pans and tilts.
    available: Option<bool>,
    presets: Vec<(u8, String)>,
    error: Option<String>,
}

/// PTZ of one camera.
pub struct Ptz {
    pub key: ChannelKey,
    /// The rules it was asked with (recorder or single camera): asked again if that changes.
    pub recorder: bool,
    tx: UnboundedSender<Cmd>,
    state: Arc<Mutex<State>>,
    /// The direction and speed being held (a move was sent, a Stop is due).
    moving: Option<(Direction, f32)>,
    /// `hold` was called since the last `release_if_unseen`: the pad is still drawn.
    seen: bool,
    /// What the camera does by itself.
    pub auto: Auto,
    asking: Option<Question>,
    /// The seconds until it returns to its guard point, while they are being picked.
    pub wait: Option<u32>,
}

impl Ptz {
    /// Ask the camera behind `opts` whether it pans and tilts, and keep a queue open for its
    /// commands. `recorder`: the device is an NVR (several channels), so a channel-less
    /// ability entry or a preset list alone doesn't make the camera a pan/tilt one.
    pub fn start(
        rt: &tokio::runtime::Handle,
        repaint: Repaint,
        key: ChannelKey,
        source: Source,
        recorder: bool,
    ) -> Self {
        let (tx, mut rx) = unbounded_channel::<Cmd>();
        let state: Arc<Mutex<State>> = Arc::default();
        let st = state.clone();
        let auto = Auto::start(rt, repaint.clone(), source.clone());
        let by_itself = auto.clone();
        rt.spawn(async move {
            let mut cam: Option<BcCamera> = None;
            let (available, list) = match &source {
                Source::Camera(opts) => ask(&mut cam, opts, recorder).await,
                Source::Sample(s) => {
                    let s = s.lock().unwrap();
                    (!s.viewer, s.presets.clone())
                }
            };
            {
                let mut s = st.lock().unwrap();
                s.available = Some(available);
                s.presets = list;
            }
            repaint();
            while let Some(cmd) = rx.recv().await {
                let error = match cmd {
                    Cmd::Turn(t, number) => {
                        let r = turn(&mut cam, &source, t).await;
                        by_itself.turned(&t, number, &r);
                        if t.asked_here() {
                            // Shown there, where the next Stop doesn't clear it.
                            repaint();
                            continue;
                        }
                        r.err()
                    }
                    Cmd::Save(name) => save(&mut cam, &source, name, &st).await.err(),
                };
                st.lock().unwrap().error = error;
                repaint();
            }
        });
        Self {
            key,
            recorder,
            tx,
            state,
            moving: None,
            seen: false,
            auto,
            asking: None,
            wait: None,
        }
    }

    /// The camera pans and tilts (false while still asking).
    pub fn available(&self) -> bool {
        self.detected() == Some(true)
    }

    /// What the camera said: None while still asking.
    pub fn detected(&self) -> Option<bool> {
        self.state.lock().unwrap().available
    }

    pub fn presets(&self) -> Vec<(u8, String)> {
        self.state.lock().unwrap().presets.clone()
    }

    pub fn error(&self) -> Option<String> {
        self.state.lock().unwrap().error.clone()
    }

    /// Call every frame the pad is drawn with the direction held now (None: nothing
    /// held). A new direction or speed sends a move; letting go sends Stop.
    pub fn hold(&mut self, dir: Option<Direction>, speed: f32) {
        self.seen = true;
        let want = dir.map(|d| (d, speed));
        if want == self.moving {
            return;
        }
        self.turn(match want {
            Some((d, s)) => Turn::Move(d, s),
            None => Turn::Stop,
        });
        self.moving = want;
    }

    /// Call once per frame before drawing: stops a move when the pad wasn't drawn last
    /// frame (Settings opened over it, say), so nothing is left holding the camera.
    pub fn release_if_unseen(&mut self) {
        if !self.seen {
            self.stop();
        }
        self.seen = false;
    }

    pub fn goto(&mut self, id: u8) {
        self.stop();
        self.turn(Turn::Goto(id));
    }

    pub fn goto_guard(&mut self) {
        self.stop();
        self.turn(Turn::Guard);
    }

    /// Start or stop the patrol `id`.
    pub fn patrol(&mut self, id: u32, start: bool) {
        self.stop();
        self.turn(Turn::Patrol { id, start });
    }

    /// Ask the user first: nothing is sent before [`Self::answer`].
    pub fn ask(&mut self, question: Question) {
        self.asking = Some(question);
    }

    pub fn asking(&self) -> Option<Question> {
        self.asking
    }

    /// The user answered the question.
    pub fn answer(&mut self, yes: bool) {
        let Some(question) = self.asking.take().filter(|_| yes) else {
            return;
        };
        self.stop();
        match question {
            Question::SaveGuard => self.auto.change(Change::SaveGuard),
            Question::Calibrate => self.turn(Turn::Calibrate),
        }
    }

    fn turn(&self, turn: Turn) {
        let number = self.auto.turning(&turn);
        let _ = self.tx.send(Cmd::Turn(turn, number));
    }

    /// Save the current position as a new preset called `name`. The free number is
    /// picked in the queue from a fresh list, so a preset added elsewhere (or by a quick
    /// second save) is never overwritten.
    pub fn save(&mut self, name: String) {
        let _ = self.tx.send(Cmd::Save(name));
    }

    fn stop(&mut self) {
        if self.moving.take().is_some() {
            self.turn(Turn::Stop);
        }
    }
}

impl Drop for Ptz {
    fn drop(&mut self) {
        // Never leave a camera turning.
        self.stop();
    }
}

async fn camera<'a>(
    cam: &'a mut Option<BcCamera>,
    opts: &LiveOpts,
) -> anyhow::Result<&'a BcCamera> {
    if cam.as_ref().is_none_or(BcCamera::is_closed) {
        *cam = Some(pipeline::connect(opts).await?);
    }
    Ok(cam.as_ref().expect("just set"))
}

/// Whether the camera pans and tilts, and its presets.
async fn ask(
    cam: &mut Option<BcCamera>,
    opts: &LiveOpts,
    recorder: bool,
) -> (bool, Vec<(u8, String)>) {
    let c = match camera(cam, opts).await {
        Ok(c) => c,
        Err(e) => {
            log::debug!("ptz on {}: {e:#}", opts.channel);
            return (false, Vec::new());
        }
    };
    let ability = match c.get_abilityinfo().await {
        Ok(info) => pans_and_tilts(&info, opts.channel, recorder),
        Err(e) => {
            log::debug!("ptz ability on {}: {e}", opts.channel);
            false
        }
    };
    let list = match c.get_ptz_preset().await {
        Ok(p) => presets(&p),
        Err(e) => {
            log::debug!("ptz presets on {}: {e}", opts.channel);
            Vec::new()
        }
    };
    (ability || (!recorder && !list.is_empty()), list)
}

/// Send one command that turns the camera. `Err` is a message for the user.
async fn turn(cam: &mut Option<BcCamera>, source: &Source, turn: Turn) -> Result<(), String> {
    let send = async {
        let opts = match source {
            Source::Camera(opts) => opts,
            Source::Sample(s) => return s.lock().unwrap().turn(&turn),
        };
        let c = camera(cam, opts).await?;
        let reply = match turn {
            Turn::Move(..) => MOVE_REPLY,
            _ => REPLY,
        };
        let sent = async {
            match turn {
                Turn::Move(d, speed) => c.send_ptz(d, speed).await,
                Turn::Stop => c.send_ptz(Direction::Stop, 0.0).await,
                Turn::Goto(id) => c.moveto_ptz_preset(id).await,
                Turn::Guard => c.goto_ptz_guard().await,
                Turn::Patrol { id, start } => c.run_ptz_patrol(id, start).await,
                Turn::Calibrate => c.calibrate_ptz().await,
            }
        };
        match tokio::time::timeout(reply, sent).await {
            Ok(r) => Ok(r?),
            Err(e) => Err(bc::bc_protocol::Error::from(e).into()),
        }
    };
    send.await.map_err(|e: anyhow::Error| {
        log::warn!("{}: {e:#}", turn.what());
        crate::guard::why(&e)
    })
}

/// Save the position as a new preset. `Err` is a message for the user.
async fn save(
    cam: &mut Option<BcCamera>,
    source: &Source,
    name: String,
    st: &Mutex<State>,
) -> Result<(), String> {
    match source {
        Source::Camera(opts) => {
            let c = camera(cam, opts).await.map_err(|e| format!("{e:#}"))?;
            save_preset(c, name, st).await
        }
        Source::Sample(s) => {
            let mut s = s.lock().unwrap();
            s.allow().map_err(|e| e.to_string())?;
            let id = free_id(&s.presets).ok_or("No free preset slot")?;
            s.presets.push((id, name));
            st.lock().unwrap().presets = s.presets.clone();
            Ok(())
        }
    }
}

/// Save the position under the lowest number the camera doesn't use right now.
/// `Err` is a message for the user (no free slot, or the camera's error).
async fn save_preset(c: &BcCamera, name: String, st: &Mutex<State>) -> Result<(), String> {
    // set_ptz_preset overwrites whatever is at the id: never pick it from a stale list.
    let fresh = presets(&c.get_ptz_preset().await.map_err(|e| e.to_string())?);
    let Some(id) = free_id(&fresh) else {
        st.lock().unwrap().presets = fresh;
        return Err(format!("No free preset slot (all {MAX_PRESET} are in use)"));
    };
    c.set_ptz_preset(id, name)
        .await
        .map_err(|e| e.to_string())?;
    let now = presets(&c.get_ptz_preset().await.map_err(|e| e.to_string())?);
    st.lock().unwrap().presets = now;
    Ok(())
}

/// Whether the ability info lets this login pan and tilt `channel`: the PTZ entry for
/// that channel lists `control_rw`. A single camera may send its entry without a channel;
/// on a `recorder` such an entry says nothing about this channel, so it doesn't count.
fn pans_and_tilts(info: &bc::bc::xml::AbilityInfo, channel: u8, recorder: bool) -> bool {
    info.ptz.as_ref().is_some_and(|t| {
        t.sub_module.iter().any(|m| {
            (m.channel_id == Some(channel) || (!recorder && m.channel_id.is_none()))
                && m.ability_value.split(',').any(|a| a.trim() == "control_rw")
        })
    })
}

fn presets(p: &bc::bc::xml::PtzPreset) -> Vec<(u8, String)> {
    let mut v: Vec<(u8, String)> = p
        .preset_list
        .preset
        .iter()
        .map(|pr| {
            let name = pr
                .name
                .clone()
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| format!("Preset {}", pr.id));
            (pr.id, name)
        })
        .collect();
    v.sort();
    v
}

/// The highest preset number Reolink cameras take.
const MAX_PRESET: u8 = 64;

/// The lowest preset number not in use (cameras number them from 1), or None when all
/// are taken.
fn free_id(used: &[(u8, String)]) -> Option<u8> {
    (1..=MAX_PRESET).find(|i| !used.iter().any(|(u, _)| u == i))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_presets_take_the_first_free_number() {
        assert_eq!(free_id(&[]), Some(1));
        assert_eq!(
            free_id(&[(1, "a".into()), (2, "b".into()), (4, "c".into())]),
            Some(3)
        );
    }

    #[test]
    fn a_full_list_has_no_free_number() {
        let full: Vec<(u8, String)> = (1..=MAX_PRESET).map(|i| (i, String::new())).collect();
        assert_eq!(free_id(&full), None);
    }

    fn info(modules: &[(Option<u8>, &str)]) -> bc::bc::xml::AbilityInfo {
        use bc::bc::xml::{AbilityInfo, AbilityInfoSubModule, AbilityInfoToken};
        AbilityInfo {
            ptz: Some(AbilityInfoToken {
                sub_module: modules
                    .iter()
                    .map(|(c, v)| AbilityInfoSubModule {
                        channel_id: *c,
                        ability_value: (*v).to_owned(),
                    })
                    .collect(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn pan_tilt_needs_control_rw_on_this_channel() {
        assert!(pans_and_tilts(
            &info(&[(Some(0), "control_rw, preset_rw")]),
            0,
            false
        ));
        assert!(pans_and_tilts(&info(&[(None, "control_rw")]), 3, false));
        // Another channel's PTZ, read-only control, or no PTZ entry: no pad.
        assert!(!pans_and_tilts(&info(&[(Some(2), "control_rw")]), 0, false));
        assert!(!pans_and_tilts(&info(&[(Some(0), "control_ro")]), 0, false));
        assert!(!pans_and_tilts(
            &bc::bc::xml::AbilityInfo::default(),
            0,
            false
        ));
    }

    #[test]
    fn a_recorder_channel_needs_its_own_control_rw() {
        // A channel-less entry is a single camera's; on an NVR it would make every fixed
        // channel look like a pan/tilt one.
        assert!(!pans_and_tilts(&info(&[(None, "control_rw")]), 3, true));
        assert!(!pans_and_tilts(&info(&[(Some(1), "control_rw")]), 3, true));
        assert!(!pans_and_tilts(&info(&[(Some(3), "preset_rw")]), 3, true));
        assert!(pans_and_tilts(
            &info(&[(Some(1), "control_rw"), (Some(3), "control_rw")]),
            3,
            true
        ));
    }

    async fn until(p: &Ptz, what: impl Fn(&Ptz) -> bool) {
        for _ in 0..4000 {
            if what(p) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("it never came to that");
    }

    async fn start(refuses: bool) -> Ptz {
        let sample = crate::guard::Sample::new(false, refuses);
        let source = Source::Sample(Arc::new(Mutex::new(sample)));
        let rt = tokio::runtime::Handle::current();
        let p = Ptz::start(&rt, Arc::new(|| {}), "cam".into(), source, false);
        until(&p, |p| p.available() && !p.auto.seen().patrols.is_empty()).await;
        p
    }

    fn running(p: &Ptz) -> Vec<u32> {
        let all = p.auto.seen().patrols;
        let on = all.iter().filter(|p| p.running == Some(true));
        on.map(|p| p.id).collect()
    }

    #[tokio::test]
    async fn a_patrol_runs_until_it_is_stopped_or_the_camera_is_moved() {
        let mut p = start(false).await;
        p.patrol(2, true);
        assert!(p.auto.busy());
        until(&p, |p| !p.auto.busy()).await;
        assert_eq!(running(&p), [2]);
        p.patrol(2, false);
        until(&p, |p| !p.auto.busy()).await;
        assert_eq!(running(&p), [0u32; 0]);
        // A move by hand: no patrol command is sent, and what the camera made of it shows.
        p.patrol(1, true);
        until(&p, |p| !p.auto.busy()).await;
        p.hold(Some(Direction::Left), 10.0);
        p.hold(None, 10.0);
        until(&p, |p| running(p).is_empty()).await;
        assert_eq!((p.auto.error(), p.error()), (None, None));
    }

    #[tokio::test]
    async fn saving_the_guard_point_and_calibrating_need_a_yes() {
        let mut p = start(false).await;
        for q in [Question::SaveGuard, Question::Calibrate] {
            p.answer(true);
            p.ask(q);
            assert_eq!(p.asking(), Some(q));
            p.answer(false);
            assert!(p.asking().is_none() && !p.auto.busy());
            p.ask(q);
            p.answer(true);
            assert!(p.asking().is_none() && p.auto.busy());
            until(&p, |p| p.auto.done().is_some() && !p.auto.busy()).await;
        }
    }

    #[tokio::test]
    async fn a_refused_command_stays_shown_after_the_next_stop() {
        let mut p = start(true).await;
        p.patrol(1, true);
        until(&p, |p| !p.auto.busy()).await;
        p.hold(Some(Direction::Up), 10.0);
        p.hold(None, 10.0);
        until(&p, |p| p.error().is_some()).await;
        assert!(p.auto.error().unwrap().starts_with("Starting the patrol"));
    }

    #[tokio::test]
    async fn commands_end_a_held_move_first() {
        let mut p = start(false).await;
        p.hold(Some(Direction::Up), 10.0);
        p.goto_guard();
        assert!(p.moving.is_none());
        p.hold(Some(Direction::Up), 10.0);
        p.ask(Question::Calibrate);
        p.answer(true);
        assert!(p.moving.is_none());
    }
}
