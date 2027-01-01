//! Optical zoom and focus of the selected camera: whether it has them, where they are, and
//! moving them.
//!
//! Offered when the camera's support list says it zooms (the rule is reolink_aio's) and it
//! then reports how far. A fixed camera behind a recorder may answer the position query
//! too, so the range alone doesn't count.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bc::bc::xml::{AbilityInfo, HelperPosition, PtzZoomFocus, Support};
use bc::bc_protocol::LensPart;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::layout::ChannelKey;
use crate::pipeline::{self, LiveOpts, Repaint};
use crate::talk::abilities;

/// How long the camera may take to answer.
const REPLY: Duration = Duration::from_secs(8);
/// How often to look where the lens is while it moves, and how many times.
const LOOK_EVERY: Duration = Duration::from_millis(700);
const LOOKS: usize = 12;

/// Where one part of the lens is, on the camera's own scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    pub min: u32,
    pub max: u32,
    pub now: u32,
}

impl Place {
    /// None for a part that can't move.
    fn from_camera(p: &HelperPosition) -> Option<Self> {
        (p.max_pos > p.min_pos).then(|| Self {
            min: p.min_pos,
            max: p.max_pos,
            now: p.cur_pos.clamp(p.min_pos, p.max_pos),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Places {
    zoom: Option<Place>,
    focus: Option<Place>,
}

impl Places {
    fn from_camera(p: &PtzZoomFocus) -> Self {
        Self {
            zoom: Place::from_camera(&p.zoom),
            focus: Place::from_camera(&p.focus),
        }
    }

    fn get(&self, part: LensPart) -> Option<Place> {
        match part {
            LensPart::Zoom => self.zoom,
            LensPart::Focus => self.focus,
        }
    }

    fn get_mut(&mut self, part: LensPart) -> Option<&mut Place> {
        match part {
            LensPart::Zoom => self.zoom.as_mut(),
            LensPart::Focus => self.focus.as_mut(),
        }
    }
}

#[derive(Default)]
struct State {
    places: Places,
    error: Option<String>,
}

/// Where the lens is.
pub enum Source {
    Camera(LiveOpts),
    /// An imaginary lens (screenshots and tests) that is where it is sent at once.
    Sample(PtzZoomFocus),
}

impl Source {
    /// Whether this login can zoom this camera at all.
    async fn zooms(&self) -> anyhow::Result<bool> {
        let Source::Camera(o) = self else {
            return Ok(true);
        };
        let cam = pipeline::connect(o).await?;
        let support = tokio::time::timeout(REPLY, cam.get_support()).await??;
        if !has_zoom(&support, o.channel) {
            return Ok(false);
        }
        // Without an answer the camera decides when it is moved.
        let info = tokio::time::timeout(REPLY, cam.get_abilityinfo()).await;
        Ok(!matches!(info, Ok(Ok(info)) if only_looks(&info, o.channel)))
    }

    async fn places(&self) -> anyhow::Result<Places> {
        Ok(match self {
            Source::Camera(o) => {
                let cam = pipeline::connect(o).await?;
                let p = tokio::time::timeout(REPLY, cam.get_lens()).await??;
                Places::from_camera(&p)
            }
            Source::Sample(p) => Places::from_camera(p),
        })
    }

    async fn go(&mut self, part: LensPart, pos: u32) -> anyhow::Result<()> {
        match self {
            Source::Camera(o) => {
                let cam = pipeline::connect(o).await?;
                tokio::time::timeout(REPLY, cam.move_lens(part, pos)).await??;
            }
            Source::Sample(p) => match part {
                LensPart::Zoom => p.zoom.cur_pos = pos,
                LensPart::Focus => p.focus.cur_pos = pos,
            },
        }
        Ok(())
    }
}

/// The support list says `channel` has a zoom lens: by the kind of pan/tilt it has, or by
/// the zoom bit.
fn has_zoom(support: &Support, channel: u8) -> bool {
    support
        .items
        .iter()
        .filter(|i| i.chn_id == u32::from(channel))
        .any(|i| {
            matches!(i.ptz_type, Some(1 | 2 | 5)) || i.ptz_control.is_some_and(|c| c >> 4 & 1 == 1)
        })
}

/// The ability info says this login may look at the camera's controls but not use them.
pub(crate) fn only_looks(info: &AbilityInfo, channel: u8) -> bool {
    let listed = abilities(&[&info.ptz], channel, true);
    listed.contains(&"control_ro") && !listed.contains(&"control_rw")
}

/// The lens of one camera.
pub struct Lens {
    pub key: ChannelKey,
    tx: UnboundedSender<(LensPart, u32)>,
    state: Arc<Mutex<State>>,
    /// A slider being moved: the lens goes there once it is let go.
    moving: Option<(LensPart, u32)>,
}

impl Lens {
    pub fn start(
        rt: &tokio::runtime::Handle,
        repaint: Repaint,
        key: ChannelKey,
        source: Source,
    ) -> Self {
        let (tx, rx) = unbounded_channel();
        let state = Arc::<Mutex<State>>::default();
        rt.spawn(run(source, rx, state.clone(), repaint));
        Self {
            key,
            tx,
            state,
            moving: None,
        }
    }

    /// Where `part` is, or is being sent. None: the camera can't move it, or hasn't
    /// answered yet.
    pub fn place(&self, part: LensPart) -> Option<Place> {
        let mut p = self.state.lock().unwrap().places.get(part)?;
        if let Some((moving, pos)) = self.moving
            && moving == part
        {
            p.now = pos;
        }
        Some(p)
    }

    pub fn error(&self) -> Option<String> {
        self.state.lock().unwrap().error.clone()
    }

    /// The slider of `part` stands at `pos`. `held`: it is still being moved.
    pub fn slide(&mut self, part: LensPart, pos: u32, held: bool) {
        if held {
            self.moving = Some((part, pos));
            return;
        }
        if self.moving.is_some_and(|(m, _)| m == part) {
            self.moving = None;
        }
        let mut s = self.state.lock().unwrap();
        if let Some(p) = s.places.get_mut(part)
            && p.now != pos
        {
            p.now = pos;
            let _ = self.tx.send((part, pos));
        }
    }
}

async fn run(
    mut source: Source,
    mut rx: UnboundedReceiver<(LensPart, u32)>,
    state: Arc<Mutex<State>>,
    repaint: Repaint,
) {
    let places = match source.zooms().await {
        Ok(true) => source.places().await,
        Ok(false) => Ok(Places::default()),
        Err(e) => Err(e),
    };
    match places {
        Ok(p) => state.lock().unwrap().places = p,
        Err(e) => log::debug!("lens: {e:#}"),
    }
    repaint();
    while let Some(first) = rx.recv().await {
        // Only where each part was sent last counts.
        let mut todo = vec![first];
        while let Ok((part, pos)) = rx.try_recv() {
            todo.retain(|(p, _)| *p != part);
            todo.push((part, pos));
        }
        let mut error = None;
        for (part, pos) in todo {
            if let Err(e) = source.go(part, pos).await {
                log::warn!("lens {part:?}: {e:#}");
                error = Some(format!("{e:#}"));
            }
        }
        state.lock().unwrap().error = error;
        repaint();
        follow(&source, &rx, &state, &repaint).await;
    }
}

/// Look where the lens is until it stands still (the camera may refocus by itself after a
/// zoom), or is sent somewhere else.
async fn follow(
    source: &Source,
    rx: &UnboundedReceiver<(LensPart, u32)>,
    state: &Mutex<State>,
    repaint: &Repaint,
) {
    let mut before = None;
    for _ in 0..LOOKS {
        if matches!(source, Source::Camera(_)) {
            tokio::time::sleep(LOOK_EVERY).await;
        }
        let Ok(now) = source.places().await else {
            return;
        };
        let mut s = state.lock().unwrap();
        // (Sent from under this lock.)
        if !rx.is_empty() {
            return;
        }
        if before == Some(now) {
            s.places = now;
            drop(s);
            repaint();
            return;
        }
        before = Some(now);
    }
}

/// The imaginary lens, with `NVRLINK_FAKE_LENS=1` (for a test clip only).
pub fn fake() -> Option<Source> {
    std::env::var("NVRLINK_FAKE_LENS")
        .is_ok_and(|v| v == "1")
        .then(|| Source::Sample(sample()))
}

fn sample() -> PtzZoomFocus {
    let at = |cur_pos, max_pos| HelperPosition {
        min_pos: 0,
        cur_pos,
        max_pos,
    };
    PtzZoomFocus {
        zoom: at(8, 32),
        focus: at(120, 230),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bc::bc::xml::{AbilityInfoSubModule, AbilityInfoToken, SupportItem};

    async fn until(l: &Lens, what: impl Fn(&Lens) -> bool) {
        for _ in 0..400 {
            if what(l) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("it never came to that");
    }

    fn start(p: PtzZoomFocus) -> Lens {
        let rt = tokio::runtime::Handle::current();
        Lens::start(&rt, Arc::new(|| {}), "cam".into(), Source::Sample(p))
    }

    #[tokio::test]
    async fn the_lens_goes_where_the_slider_is_let_go() {
        let mut l = start(sample());
        until(&l, |l| l.place(LensPart::Zoom).is_some()).await;
        l.slide(LensPart::Zoom, 20, true);
        // Shown there, and not sent yet.
        assert_eq!(l.place(LensPart::Zoom).unwrap().now, 20);
        assert_eq!(l.state.lock().unwrap().places.zoom.unwrap().now, 8);
        l.slide(LensPart::Zoom, 24, false);
        assert_eq!(l.place(LensPart::Zoom).unwrap().now, 24);
        // The other slider, standing still, neither stops this one nor moves.
        l.slide(LensPart::Zoom, 30, true);
        l.slide(LensPart::Focus, 120, false);
        assert_eq!(l.place(LensPart::Zoom).unwrap().now, 30);
        assert_eq!(l.place(LensPart::Focus).unwrap().now, 120);
    }

    #[tokio::test]
    async fn a_part_that_cannot_move_has_no_slider() {
        let mut p = sample();
        p.focus = HelperPosition::default();
        let l = start(p);
        until(&l, |l| l.place(LensPart::Zoom).is_some()).await;
        assert_eq!(l.place(LensPart::Focus), None);
    }

    #[tokio::test]
    async fn the_position_shown_is_the_cameras() {
        // The camera says afterwards that the lens is somewhere else.
        let (tx, rx) = unbounded_channel();
        let state = Mutex::new(State::default());
        let repaint: Repaint = Arc::new(|| {});
        follow(&Source::Sample(sample()), &rx, &state, &repaint).await;
        assert_eq!(state.lock().unwrap().places.zoom.unwrap().now, 8);
        // Unless it was sent on meanwhile: then that is shown.
        *state.lock().unwrap() = State::default();
        tx.send((LensPart::Zoom, 3)).unwrap();
        follow(&Source::Sample(sample()), &rx, &state, &repaint).await;
        assert_eq!(state.lock().unwrap().places.zoom, None);
    }

    #[test]
    fn only_a_camera_listed_with_a_zoom_lens_has_one() {
        let item = |chn_id, ptz_type, ptz_control| SupportItem {
            chn_id,
            ptz_type,
            ptz_control,
            ..Default::default()
        };
        let s = Support {
            items: vec![
                item(0, Some(2), None),
                item(1, Some(3), Some(0b100)),
                item(2, None, Some(0b1_0000)),
                item(3, Some(0), None),
            ],
            ..Default::default()
        };
        let zooms: Vec<bool> = (0..5).map(|c| has_zoom(&s, c)).collect();
        // Pan, tilt and zoom; pan and tilt only; zoom only; fixed; not listed.
        assert_eq!(zooms, [true, false, true, false, false]);
    }

    #[test]
    fn a_login_that_may_only_look_gets_no_zoom() {
        let info = |v: &str| AbilityInfo {
            ptz: Some(AbilityInfoToken {
                sub_module: vec![AbilityInfoSubModule {
                    channel_id: Some(1),
                    ability_value: v.into(),
                }],
            }),
            ..Default::default()
        };
        assert!(only_looks(&info("control_ro, preset_ro"), 1));
        assert!(!only_looks(&info("control_rw, preset_ro"), 1));
        // Nothing said about this camera.
        assert!(!only_looks(&info("control_ro"), 0));
    }
}
