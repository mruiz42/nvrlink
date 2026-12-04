//! Pan/tilt of the camera shown alone: whether it can, its presets, and the commands.
//!
//! Commands go through one queue per camera, in order (a Stop can't overtake the move it
//! ends). Holding a direction sends one move; letting go sends Stop.
//!
//! The pad shows only when the camera says it can pan and tilt (the `control_rw` PTZ
//! ability for its channel) or, on a single camera, already has presets. An NVR answers
//! the preset query for its fixed cameras too, and a dead pad would take the arrow keys
//! away from paging, so on a recorder only an ability entry naming the channel counts.

use std::sync::{Arc, Mutex};

use bc::bc_protocol::{BcCamera, Direction};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::layout::ChannelKey;
use crate::pipeline::{self, LiveOpts, Repaint};

/// Default speed, on the camera's scale (1–64).
pub const DEFAULT_SPEED: f32 = 32.0;

enum Cmd {
    Move(Direction, f32),
    Stop,
    Goto(u8),
    Save(String),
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
}

impl Ptz {
    /// Ask the camera behind `opts` whether it pans and tilts, and keep a queue open for its
    /// commands. `recorder`: the device is an NVR (several channels), so a channel-less
    /// ability entry or a preset list alone doesn't make the camera a pan/tilt one.
    pub fn start(
        rt: &tokio::runtime::Handle,
        repaint: Repaint,
        key: ChannelKey,
        opts: LiveOpts,
        recorder: bool,
    ) -> Self {
        let (tx, mut rx) = unbounded_channel::<Cmd>();
        let state: Arc<Mutex<State>> = Arc::default();
        let st = state.clone();
        rt.spawn(async move {
            let mut cam: Option<BcCamera> = None;
            match camera(&mut cam, &opts).await {
                Ok(c) => {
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
                    let mut s = st.lock().unwrap();
                    s.available = Some(ability || (!recorder && !list.is_empty()));
                    s.presets = list;
                }
                Err(e) => {
                    log::debug!("ptz on {}: {e:#}", opts.channel);
                    st.lock().unwrap().available = Some(false);
                }
            }
            repaint();
            while let Some(cmd) = rx.recv().await {
                let c = match camera(&mut cam, &opts).await {
                    Ok(c) => c,
                    Err(e) => {
                        st.lock().unwrap().error = Some(format!("{e:#}"));
                        repaint();
                        continue;
                    }
                };
                let r = match cmd {
                    Cmd::Move(d, speed) => c.send_ptz(d, speed).await.map_err(|e| e.to_string()),
                    Cmd::Stop => c
                        .send_ptz(Direction::Stop, 0.0)
                        .await
                        .map_err(|e| e.to_string()),
                    Cmd::Goto(id) => c.moveto_ptz_preset(id).await.map_err(|e| e.to_string()),
                    Cmd::Save(name) => save_preset(c, name, &st).await,
                };
                st.lock().unwrap().error = r.err();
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
        let _ = self.tx.send(match want {
            Some((d, s)) => Cmd::Move(d, s),
            None => Cmd::Stop,
        });
        self.moving = want;
    }

    /// Call once per frame before drawing: stops a move when the pad wasn't drawn last
    /// frame (Settings opened over it, say), so nothing is left holding the camera.
    pub fn release_if_unseen(&mut self) {
        if !self.seen && self.moving.is_some() {
            let _ = self.tx.send(Cmd::Stop);
            self.moving = None;
        }
        self.seen = false;
    }

    pub fn goto(&mut self, id: u8) {
        self.stop();
        let _ = self.tx.send(Cmd::Goto(id));
    }

    /// Save the current position as a new preset called `name`. The free number is
    /// picked in the queue from a fresh list, so a preset added elsewhere (or by a quick
    /// second save) is never overwritten.
    pub fn save(&mut self, name: String) {
        let _ = self.tx.send(Cmd::Save(name));
    }

    fn stop(&mut self) {
        if self.moving.take().is_some() {
            let _ = self.tx.send(Cmd::Stop);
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
}
