//! The siren of the selected camera: whether it has one, and sounding it after asking.
//!
//! Offered when the camera's support list says it has one that can be played (the rule is
//! reolink_aio's). It sounds once per request and stops by itself, so nothing that goes
//! wrong here can leave it on.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bc::bc::xml::Support;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::layout::ChannelKey;
use crate::pipeline::{self, LiveOpts, Repaint};

/// How long the camera may take to answer.
const REPLY: Duration = Duration::from_secs(8);

/// How the last request went.
#[derive(Clone, Debug)]
pub enum Outcome {
    Sending,
    /// The camera took it.
    Sounded(Instant),
    Failed(String),
}

#[derive(Default)]
struct State {
    has: bool,
    outcome: Option<Outcome>,
}

/// Where the siren is.
pub enum Source {
    Camera(LiveOpts),
    /// An imaginary siren (screenshots and tests), which makes no sound. It takes a request,
    /// or refuses it with this.
    Sample(Result<(), String>),
}

impl Source {
    async fn has(&self) -> anyhow::Result<bool> {
        let Source::Camera(o) = self else {
            return Ok(true);
        };
        let cam = pipeline::connect(o).await?;
        let support = tokio::time::timeout(REPLY, cam.get_support()).await??;
        Ok(has_siren(&support, o.channel))
    }

    /// Sound it once. Never repeated by itself: without an answer it may have sounded.
    async fn sound(&self) -> anyhow::Result<()> {
        match self {
            Source::Camera(o) => {
                let cam = pipeline::connect(o).await?;
                match tokio::time::timeout(REPLY, cam.sound_siren()).await {
                    Ok(answer) => Ok(answer?),
                    Err(_) => anyhow::bail!("the camera didn't answer; it may have sounded"),
                }
            }
            Source::Sample(answer) => answer.clone().map_err(anyhow::Error::msg),
        }
    }
}

/// The support list says `channel` has a siren that can be played: the third bit of its
/// audio abilities.
fn has_siren(support: &Support, channel: u8) -> bool {
    support
        .items
        .iter()
        .filter(|i| i.chn_id == u32::from(channel))
        .any(|i| i.audio_version.is_some_and(|v| v >> 2 & 1 == 1))
}

/// The siren of one camera.
pub struct Siren {
    pub key: ChannelKey,
    tx: UnboundedSender<()>,
    state: Arc<Mutex<State>>,
    /// The question whether to sound it is open.
    asking: bool,
}

impl Siren {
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
            asking: false,
        }
    }

    /// Whether the camera has one (false until it has answered).
    pub fn available(&self) -> bool {
        self.state.lock().unwrap().has
    }

    pub fn outcome(&self) -> Option<Outcome> {
        self.state.lock().unwrap().outcome.clone()
    }

    fn sending(&self) -> bool {
        matches!(self.outcome(), Some(Outcome::Sending))
    }

    /// Ask the user first: nothing is sent before [`Self::answer`].
    pub fn ask(&mut self) {
        self.asking = self.available() && !self.sending();
    }

    pub fn asking(&self) -> bool {
        self.asking
    }

    /// The user answered the question.
    pub fn answer(&mut self, yes: bool) {
        if std::mem::take(&mut self.asking) && yes {
            self.state.lock().unwrap().outcome = Some(Outcome::Sending);
            let _ = self.tx.send(());
        }
    }
}

async fn run(
    source: Source,
    mut rx: UnboundedReceiver<()>,
    state: Arc<Mutex<State>>,
    repaint: Repaint,
) {
    match source.has().await {
        Ok(has) => state.lock().unwrap().has = has,
        Err(e) => log::debug!("siren: {e:#}"),
    }
    repaint();
    while rx.recv().await.is_some() {
        let outcome = match source.sound().await {
            Ok(()) => Outcome::Sounded(Instant::now()),
            Err(e) => {
                log::warn!("siren: {e:#}");
                Outcome::Failed(format!("{e:#}"))
            }
        };
        state.lock().unwrap().outcome = Some(outcome);
        repaint();
    }
}

/// The imaginary siren, with `NVRLINK_FAKE_SIREN=1`, or `refuses` for one that fails (for a
/// test clip only).
pub fn fake() -> Option<Source> {
    match std::env::var("NVRLINK_FAKE_SIREN").ok()?.as_str() {
        "1" => Some(Source::Sample(Ok(()))),
        "refuses" => Some(Source::Sample(Err("the camera refused it".into()))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bc::bc::xml::SupportItem;

    async fn until(s: &Siren, what: impl Fn(&Siren) -> bool) {
        for _ in 0..400 {
            if what(s) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("it never came to that");
    }

    async fn start(answer: Result<(), String>) -> Siren {
        let rt = tokio::runtime::Handle::current();
        let source = Source::Sample(answer);
        let s = Siren::start(&rt, Arc::new(|| {}), "cam".into(), source);
        until(&s, Siren::available).await;
        s
    }

    #[tokio::test]
    async fn it_sounds_only_after_a_yes() {
        let mut s = start(Ok(())).await;
        // No question was open.
        s.answer(true);
        assert!(s.outcome().is_none());
        s.ask();
        assert!(s.asking() && s.outcome().is_none());
        s.answer(false);
        assert!(!s.asking() && s.outcome().is_none());
        s.ask();
        s.answer(true);
        // One yes is for one time.
        assert!(!s.asking());
        until(&s, |s| matches!(s.outcome(), Some(Outcome::Sounded(_)))).await;
    }

    #[tokio::test]
    async fn a_refusal_is_shown() {
        let mut s = start(Err("no".into())).await;
        s.ask();
        s.answer(true);
        until(
            &s,
            |s| matches!(s.outcome(), Some(Outcome::Failed(why)) if why == "no"),
        )
        .await;
    }

    #[test]
    fn only_a_camera_listed_with_a_siren_has_one() {
        let item = |chn_id, audio_version| SupportItem {
            chn_id,
            audio_version,
            ..Default::default()
        };
        let s = Support {
            items: vec![item(0, Some(0b111)), item(1, Some(0b011)), item(2, None)],
            ..Default::default()
        };
        let has: Vec<bool> = (0..4).map(|c| has_siren(&s, c)).collect();
        assert_eq!(has, [true, false, false, false]);
    }
}
