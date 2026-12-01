//! Pan/tilt of the camera shown alone: whether it can, its presets, and the commands.
//!
//! Commands go through one queue per camera, in order (a Stop can't overtake the move it
//! ends). Holding a direction sends one move; letting go sends Stop.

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
    Save(u8, String),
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
    tx: UnboundedSender<Cmd>,
    state: Arc<Mutex<State>>,
    /// The direction being held (a move was sent, a Stop is due).
    moving: Option<Direction>,
}

impl Ptz {
    /// Ask the camera behind `opts` whether it pans and tilts, and keep a queue open for its
    /// commands.
    pub fn start(
        rt: &tokio::runtime::Handle,
        repaint: Repaint,
        key: ChannelKey,
        opts: LiveOpts,
    ) -> Self {
        let (tx, mut rx) = unbounded_channel::<Cmd>();
        let state: Arc<Mutex<State>> = Arc::default();
        let st = state.clone();
        rt.spawn(async move {
            let mut cam: Option<BcCamera> = None;
            // Its presets: they also tell whether it has PTZ at all.
            match camera(&mut cam, &opts).await {
                Ok(c) => match c.get_ptz_preset().await {
                    Ok(p) => {
                        let mut s = st.lock().unwrap();
                        s.available = Some(true);
                        s.presets = presets(&p);
                    }
                    Err(e) => {
                        log::debug!("ptz on {}: {e}", opts.channel);
                        st.lock().unwrap().available = Some(false);
                    }
                },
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
                    Cmd::Move(d, speed) => c.send_ptz(d, speed).await,
                    Cmd::Stop => c.send_ptz(Direction::Stop, 0.0).await,
                    Cmd::Goto(id) => c.moveto_ptz_preset(id).await,
                    Cmd::Save(id, name) => match c.set_ptz_preset(id, name).await {
                        Ok(()) => c.get_ptz_preset().await.map(|p| {
                            st.lock().unwrap().presets = presets(&p);
                        }),
                        Err(e) => Err(e),
                    },
                };
                st.lock().unwrap().error = r.err().map(|e| e.to_string());
                repaint();
            }
        });
        Self {
            key,
            tx,
            state,
            moving: None,
        }
    }

    /// The camera pans and tilts (false while still asking).
    pub fn available(&self) -> bool {
        self.state.lock().unwrap().available == Some(true)
    }

    pub fn presets(&self) -> Vec<(u8, String)> {
        self.state.lock().unwrap().presets.clone()
    }

    pub fn error(&self) -> Option<String> {
        self.state.lock().unwrap().error.clone()
    }

    /// Call every frame with the direction held now (None: nothing held).
    pub fn hold(&mut self, dir: Option<Direction>, speed: f32) {
        if dir == self.moving {
            return;
        }
        let _ = self.tx.send(match dir {
            Some(d) => Cmd::Move(d, speed),
            None => Cmd::Stop,
        });
        self.moving = dir;
    }

    pub fn goto(&mut self, id: u8) {
        self.hold(None, 0.0);
        let _ = self.tx.send(Cmd::Goto(id));
    }

    /// Save the current position as a new preset called `name`.
    pub fn save(&mut self, name: String) {
        let id = free_id(&self.presets());
        let _ = self.tx.send(Cmd::Save(id, name));
    }
}

impl Drop for Ptz {
    fn drop(&mut self) {
        // Never leave a camera turning.
        if self.moving.is_some() {
            let _ = self.tx.send(Cmd::Stop);
        }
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

/// The lowest preset number not in use (cameras number them from 1; 64 at most).
fn free_id(used: &[(u8, String)]) -> u8 {
    (1..=64)
        .find(|i| !used.iter().any(|(u, _)| u == i))
        .unwrap_or(64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_presets_take_the_first_free_number() {
        assert_eq!(free_id(&[]), 1);
        assert_eq!(
            free_id(&[(1, "a".into()), (2, "b".into()), (4, "c".into())]),
            3
        );
    }
}
