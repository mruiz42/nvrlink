//! Hold to talk: the computer's microphone through the speaker of the selected camera
//! (clicked, or shown alone), in any layout.
//!
//! Offered when the camera answers the talk ability query with a config we can send. The
//! ability info only rules a camera out when it lists two-way audio as read-only for this
//! login; some cameras with a speaker (the E1 Pro) don't list it at all. Sound goes out only while the mic button or the T key is held: letting go,
//! the window losing focus, leaving the view or an error all stop it ([`Hold`]).
//!
//! While held, a thread captures the default input with cpal (through rodio's re-export),
//! mixes it to mono, resamples it linearly to the camera's rate and encodes it as ADPCM
//! blocks ([`Blocks`]). A tokio task streams the blocks with
//! [`bc::bc_protocol::BcCamera::talk_stream_async`], which stops the talk once the
//! speaker has played what it got. A busy speaker (422) is taken over.
//!
//! On release, what was already queued (at most about 2 s) may finish playing, but only
//! if the camera had accepted the talk before the release; let go earlier, nothing is
//! sent at all. The connection gets [`CONNECT_TIMEOUT`].
//!
//! `NVRLINK_FAKE_TALK=1` (with `--file` only) shows the mic button on the first test clip,
//! opened alone (selected in the grid with `NVRLINK_FAKE_TALK_GRID=1`), with no microphone
//! or network behind it; `NVRLINK_FAKE_TALK=on-air`
//! shows it held. For offline screenshots.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bc::bc::xml::{AbilityInfo, AbilityInfoToken, AudioConfig, TalkAbility, TalkConfig};
use eframe::egui::{self, Align2, Color32, CursorIcon, FontId, Id, Rect, Sense, Stroke, vec2};
use rodio::cpal::{
    self, FromSample, Sample, SampleFormat, SizedSample,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use tokio::sync::{mpsc, oneshot};
use video::AdpcmEncoder;

use crate::layout::ChannelKey;
use crate::pipeline::{self, LiveOpts, Repaint};

/// The on-air colour: the outline and the "● Talking" label.
const ON_AIR: Color32 = Color32::from_rgb(235, 60, 50);

/// Blocks queued for the network before the newest are dropped (32 × 64 ms ≈ 2 s): a
/// slow link costs words, not a growing delay.
const QUEUED_BLOCKS: usize = 32;

/// How long a talk waits for the connection before giving up: past this the user has
/// usually let go, and words spoken then must not come out of the camera later.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// The first and the longest wait before asking a camera again whether it talks.
const ASK_RETRY_FIRST: Duration = Duration::from_secs(2);
const ASK_RETRY_MAX: Duration = Duration::from_secs(30);
/// How long the talk ability query may take. A camera that doesn't talk may never answer.
const ASK_TIMEOUT: Duration = Duration::from_secs(10);

/// Microphone buffers queued between the audio callback and the encoder thread.
const QUEUED_BUFFERS: usize = 64;

/// How long the microphone may give pure silence before the user is told to check its
/// permission (macOS delivers zeros, not an error, until access is granted).
const QUIET_AFTER: Duration = Duration::from_millis(1500);

/// What the background tasks report, read by the UI each frame.
#[derive(Default)]
struct Shared {
    /// None until the camera answered: whether it talks.
    available: Option<bool>,
    config: Option<TalkConfig>,
    /// The last talk's error, shown until the next talk starts.
    error: Option<String>,
    /// The session (by number) that failed: the hold ends until released.
    failed: Option<u64>,
    /// The latest session started: errors of older ones are only logged.
    current: u64,
    /// The microphone gave only silence so far (no permission, or muted).
    quiet_mic: bool,
    /// The button was pressed but the camera offered no usable two-way audio (only
    /// reachable when the control is forced on in Settings).
    not_offered: bool,
    /// The button was pressed (forced on in Settings) before the camera answered.
    still_asking: bool,
}

impl Shared {
    fn fail(&mut self, session: u64, error: String) {
        log::warn!("talk: {error}");
        // An earlier talk ending badly (its playout, say) mustn't show during this one.
        if session != self.current {
            return;
        }
        self.error = Some(error);
        self.failed = Some(session);
    }
}

/// One talk in progress: dropping it stops the microphone, which ends the talk once
/// the speaker has played what was sent.
struct Session {
    id: u64,
    stop: Arc<AtomicBool>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Talk to one camera.
pub struct Talk {
    pub key: ChannelKey,
    /// The rules it was asked with (recorder or single camera): asked again if that changes.
    pub recorder: bool,
    /// Asked with the button forced on ("Always show"): asked again if that changes.
    pub forced: bool,
    repaint: Repaint,
    shared: Arc<Mutex<Shared>>,
    hold: Hold,
    session: Option<Session>,
    sessions: u64,
    link: Link,
}

/// Where the sound goes.
enum Link {
    Camera {
        rt: tokio::runtime::Handle,
        opts: LiveOpts,
        /// One talk at a time on this camera: a new one waits for the last one's
        /// playout and stop, so it doesn't cut it off with its own reset.
        turn: Arc<tokio::sync::Mutex<()>>,
        /// The talk ability query (retried until it answers); stopped with the view.
        asking: tokio::task::AbortHandle,
    },
    /// `NVRLINK_FAKE_TALK` on a test clip: the control and the on-air state only, with
    /// no microphone and no network. `held`: on air as if held (for screenshots).
    Fake { held: bool },
}

/// The env switch for offline screenshots of the talk control (with `--file` only):
/// `1` shows the mic button on the selected clip, `on-air` also shows it held.
pub const FAKE_ENV: &str = "NVRLINK_FAKE_TALK";

/// [`FAKE_ENV`]: None when off, else whether the control shows as held.
pub fn fake_mode() -> Option<bool> {
    match std::env::var(FAKE_ENV).ok()?.as_str() {
        "1" => Some(false),
        "on-air" => Some(true),
        other => {
            log::warn!("{FAKE_ENV}={other} isn't 1 or on-air; ignored");
            None
        }
    }
}

impl Talk {
    /// Ask the camera behind `opts` whether it talks, and in which format. `recorder`: the
    /// device is an NVR (several channels), where only an ability entry naming the channel
    /// counts. An unlisted recorder channel is never offered under Auto; it is asked for its
    /// format only when `forced` (the user chose "Always show"), and a "no" or a silent
    /// reply settles it (connection errors are retried, as for any camera).
    pub fn start(
        rt: &tokio::runtime::Handle,
        repaint: Repaint,
        key: ChannelKey,
        opts: LiveOpts,
        recorder: bool,
        forced: bool,
    ) -> Self {
        let shared: Arc<Mutex<Shared>> = Arc::default();
        let st = shared.clone();
        let o = opts.clone();
        let rp = repaint.clone();
        // A failed query (the connection signing in again, a timeout) says nothing about
        // the camera: ask again, less often each time, until it answers.
        let asking = rt.spawn(async move {
            let mut wait = ASK_RETRY_FIRST;
            let config = loop {
                match ask(&o, recorder, forced).await {
                    Ok(a) => {
                        log::info!(
                            "talk on channel {}: {}",
                            o.channel,
                            if a.offered {
                                "offered"
                            } else if a.config.is_some() {
                                "not listed by the recorder; format kept for Always show"
                            } else {
                                "not offered (the camera doesn't talk)"
                            }
                        );
                        break a;
                    }
                    Err(e) => log::info!(
                        "talk on channel {}: couldn't ask ({e:#}); asking again in {wait:?}",
                        o.channel
                    ),
                }
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(ASK_RETRY_MAX);
            };
            let mut s = st.lock().unwrap();
            s.available = Some(config.offered);
            s.config = config.config;
            // A press while asking showed "still checking": now say what was found.
            if s.still_asking {
                s.still_asking = false;
                s.not_offered = s.config.is_none();
            }
            drop(s);
            rp();
        });
        Self {
            key,
            recorder,
            forced,
            repaint,
            shared,
            hold: Hold::default(),
            session: None,
            sessions: 0,
            link: Link::Camera {
                rt: rt.clone(),
                opts,
                turn: Arc::default(),
                asking: asking.abort_handle(),
            },
        }
    }

    /// [`FAKE_ENV`]: a talk control for a test clip that sends nothing anywhere. `held`:
    /// shown on air from the start.
    pub fn fake(repaint: Repaint, key: ChannelKey, held: bool) -> Self {
        let shared = Shared {
            available: Some(true),
            ..Default::default()
        };
        Self {
            key,
            recorder: false,
            forced: false,
            repaint,
            shared: Arc::new(Mutex::new(shared)),
            hold: Hold::default(),
            session: None,
            sessions: 0,
            link: Link::Fake { held },
        }
    }

    /// The camera talks (false while still asking).
    pub fn available(&self) -> bool {
        self.detected() == Some(true)
    }

    /// What the camera said: None while still asking.
    pub fn detected(&self) -> Option<bool> {
        self.shared.lock().unwrap().available
    }

    /// Sound is going out (the control is held).
    pub fn on_air(&self) -> bool {
        self.hold.on()
    }

    /// Call every frame the control is drawn, with whether it is held now.
    pub fn hold(&mut self, held: bool) {
        let held = held || matches!(self.link, Link::Fake { held: true });
        let failed = self.shared.lock().unwrap().failed.take();
        if let Some(id) = failed
            && self.session.as_ref().is_some_and(|s| s.id == id)
            && self.hold.fail() == Some(Edge::Stop)
        {
            self.session = None;
        }
        match self.hold.update(held) {
            Some(Edge::Start) => self.begin(),
            Some(Edge::Stop) => self.session = None,
            None => {}
        }
    }

    /// Call once per frame before drawing: stops the talk when its control wasn't drawn
    /// last frame (Settings opened over it, say).
    pub fn release_if_unseen(&mut self) {
        if self.hold.end_frame() == Some(Edge::Stop) {
            self.session = None;
        }
    }

    /// Toolbar notice: why the last talk failed, or a silent microphone.
    pub fn notice(&self, ui: &mut egui::Ui) {
        let s = self.shared.lock().unwrap();
        if let Some(e) = &s.error {
            ui.separator();
            ui.colored_label(crate::app::ERROR_TEXT, format!("Talk failed: {e}"));
        } else if s.still_asking {
            ui.separator();
            ui.colored_label(
                crate::app::ERROR_TEXT,
                "Still checking whether this camera talks; try again in a moment",
            );
        } else if s.not_offered {
            ui.separator();
            ui.colored_label(
                crate::app::ERROR_TEXT,
                "This camera didn't offer two-way audio",
            );
        } else if s.quiet_mic && self.on_air() {
            ui.separator();
            ui.colored_label(crate::app::ERROR_TEXT, "Microphone silent")
                .on_hover_text(
                    "No sound from the microphone. Check that nvrlink (or the terminal it \
                     runs from) may use it: System Settings → Privacy & Security → Microphone.",
                );
        }
    }

    /// Start a talk: the microphone thread, then the stream to the camera once the
    /// microphone runs.
    fn begin(&mut self) {
        let Link::Camera { rt, opts, turn, .. } = &self.link else {
            // Fake: on air with nothing behind it.
            return;
        };
        self.sessions += 1;
        let id = self.sessions;
        let config = {
            let mut s = self.shared.lock().unwrap();
            s.error = None;
            s.quiet_mic = false;
            s.not_offered = false;
            s.still_asking = false;
            s.current = id;
            s.config.clone()
        };
        let Some(config) = config else {
            // Drawn only when available, unless forced on in Settings: then the camera
            // may have said no, or not answered yet, which the user should hear about (no
            // guessed format).
            let mut s = self.shared.lock().unwrap();
            s.not_offered = s.available == Some(false);
            s.still_asking = s.available.is_none();
            drop(s);
            self.hold.fail();
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        let (block_tx, block_rx) = mpsc::channel(QUEUED_BLOCKS);
        let (ready_tx, ready_rx) = oneshot::channel();
        let mic = Mic {
            session: id,
            rate: u32::from(config.audio_config.sample_rate),
            block_samples: usize::from(config.audio_config.length_per_encoder),
            stop: stop.clone(),
            out: block_tx,
            shared: self.shared.clone(),
            repaint: self.repaint.clone(),
        };
        let spawned = std::thread::Builder::new()
            .name("talk-mic".into())
            .spawn(move || mic.run(ready_tx));
        if let Err(e) = spawned {
            self.shared
                .lock()
                .unwrap()
                .fail(id, format!("could not start the microphone thread: {e}"));
            self.hold.fail();
            return;
        }
        let (opts, shared, repaint, turn, released) = (
            opts.clone(),
            self.shared.clone(),
            self.repaint.clone(),
            turn.clone(),
            stop.clone(),
        );
        rt.spawn(async move {
            let _turn = turn.lock_owned().await;
            let r = match ready_rx.await {
                Ok(Ok(())) => stream(&opts, block_rx, config, released).await,
                Ok(Err(e)) => Err(anyhow::anyhow!(e)),
                // The microphone thread ended before starting (the talk was let go).
                Err(_) => Ok(()),
            };
            if let Err(e) = r {
                shared.lock().unwrap().fail(id, format!("{e:#}"));
                repaint();
            }
        });
        self.session = Some(Session { id, stop });
    }
}

impl Drop for Talk {
    fn drop(&mut self) {
        // Leaving the view: never leave the microphone on.
        self.session = None;
        if let Link::Camera { asking, .. } = &self.link {
            asking.abort();
        }
    }
}

/// Send the blocks to the camera; ends once it has played them and stopped.
///
/// `released` is set when the control is let go. Audio goes out only if the talk had
/// started (the camera accepted the talk config) before that; then what is already
/// queued (at most [`QUEUED_BLOCKS`]) may finish playing. Let go earlier, while
/// waiting for the last talk, the connection or the camera, nothing is sent.
async fn stream(
    opts: &LiveOpts,
    blocks: mpsc::Receiver<Vec<u8>>,
    config: TalkConfig,
    released: Arc<AtomicBool>,
) -> anyhow::Result<()> {
    let held = move || !released.load(Ordering::Relaxed);
    if !held() {
        return Ok(());
    }
    let cam = match tokio::time::timeout(CONNECT_TIMEOUT, pipeline::connect(opts)).await {
        Ok(cam) => cam?,
        Err(_) => anyhow::bail!(
            "no connection to the camera within {} s",
            CONNECT_TIMEOUT.as_secs()
        ),
    };
    if !held() {
        return Ok(());
    }
    cam.talk_stream_async_if(blocks, config, held).await?;
    Ok(())
}

/// What asking a camera about talk found.
struct Answer {
    /// Auto shows the talk button: the camera offers two-way audio by nvrlink's rules.
    offered: bool,
    /// The format to send in, when the camera gave one we can use. On a recorder channel
    /// the recorder doesn't list, this can be set while `offered` is false: the recorder
    /// answers the talk query for every channel, so it's asked (and kept) only for
    /// "Always show".
    config: Option<TalkConfig>,
}

/// Whether the camera behind `opts` talks, and the talk config to use.
async fn ask(opts: &LiveOpts, recorder: bool, forced: bool) -> anyhow::Result<Answer> {
    const NO: Answer = Answer {
        offered: false,
        config: None,
    };
    let cam = pipeline::connect(opts).await?;
    let listed = match talk_listing(&cam.get_abilityinfo().await?, opts.channel, recorder) {
        Listing::ReadOnly => {
            log::info!("talk: this login may not talk (two_way_audio is read-only)");
            return Ok(Answer {
                offered: false,
                config: None,
            });
        }
        Listing::ReadWrite => true,
        Listing::Absent => false,
    };
    // An NVR answers the talk query for fixed cameras too: on a recorder, unlisted means
    // not offered, whatever the reply says (the reply is still kept for "Always show").
    let trusted = listed || !recorder;
    if !trusted {
        log::info!("talk: the recorder lists no two-way audio for this channel");
        if !forced {
            // Decided at once: Auto never shows it, so there is nothing to ask.
            return Ok(NO);
        }
        // "Always show": take the format if the recorder gives one, and settle on any
        // failure (no retries for a channel the recorder doesn't list).
        return Ok(
            match tokio::time::timeout(ASK_TIMEOUT, cam.talk_ability()).await {
                Ok(Ok(ability)) => Answer {
                    offered: false,
                    config: talk_config(&ability, opts.channel),
                },
                Ok(Err(e @ bc::bc_protocol::Error::MissingAbility { .. })) => {
                    log::info!("talk: forced on, but the recorder said no: {e}");
                    NO
                }
                // A connection problem says nothing about the camera: ask again.
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => {
                    log::info!("talk: forced on, but the talk query got no answer");
                    NO
                }
            },
        );
    }
    let reply = match tokio::time::timeout(ASK_TIMEOUT, cam.talk_ability()).await {
        Ok(reply) => reply,
        // Silent, and the ability info doesn't say it talks: it doesn't.
        Err(_) if !listed => {
            log::info!(
                "talk: no answer to the talk query in {} s; taken as no talk",
                ASK_TIMEOUT.as_secs()
            );
            return Ok(Answer {
                offered: false,
                config: None,
            });
        }
        // It says it talks: a slow moment, ask again.
        Err(_) => anyhow::bail!("no answer to the talk query in {} s", ASK_TIMEOUT.as_secs()),
    };
    let config = match reply {
        Ok(ability) => {
            let config = talk_config(&ability, opts.channel);
            if config.is_none() {
                log::info!("talk: the camera's talk format isn't one we can send: {ability:?}");
            }
            config
        }
        // The camera said no: it doesn't talk (not a failure to retry).
        Err(e @ bc::bc_protocol::Error::MissingAbility { .. }) => {
            log::info!("talk: {e}");
            None
        }
        Err(e) => return Err(e.into()),
    };
    Ok(Answer {
        offered: trusted && config.is_some(),
        config,
    })
}

/// What the ability info says about two-way audio on a channel.
#[derive(Debug, PartialEq, Eq)]
enum Listing {
    /// `two_way_audio_rw`: this login may talk.
    ReadWrite,
    /// Only `two_way_audio_ro`: this login may not talk (don't ask).
    ReadOnly,
    /// Not listed: ask the camera, since some with a speaker (the E1 Pro, firmware v3.1)
    /// leave it out.
    Absent,
}

/// What `groups` of the ability info list for `channel` (`name_rw`, `name_ro`). A single
/// camera may send its entry without a channel; on a `recorder` such an entry says nothing
/// about this channel, so it doesn't count.
pub(crate) fn abilities<'a>(
    groups: &[&'a Option<AbilityInfoToken>],
    channel: u8,
    recorder: bool,
) -> Vec<&'a str> {
    groups
        .iter()
        .flat_map(|t| t.iter())
        .flat_map(|t| &t.sub_module)
        .filter(|m| m.channel_id == Some(channel) || (!recorder && m.channel_id.is_none()))
        .flat_map(|m| m.ability_value.split(','))
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .collect()
}

/// Two-way audio for `channel` in the ability info. A single camera may send its entry
/// without a channel; on a `recorder` only an entry naming the channel counts.
fn talk_listing(info: &AbilityInfo, channel: u8, recorder: bool) -> Listing {
    let values = abilities(
        &[
            &info.system,
            &info.network,
            &info.alarm,
            &info.image,
            &info.video,
            &info.security,
            &info.replay,
            &info.ptz,
            &info.io,
            &info.streaming,
        ],
        channel,
        recorder,
    );
    if values.contains(&"two_way_audio_rw") {
        Listing::ReadWrite
    } else if values.contains(&"two_way_audio_ro") {
        Listing::ReadOnly
    } else {
        Listing::Absent
    }
}

/// The talk config to send: the first of each list the device offers (as neolink does),
/// if its audio is ADPCM in a block size and rate we can make.
fn talk_config(t: &TalkAbility, channel: u8) -> Option<TalkConfig> {
    let duplex = t.duplex_list.first()?;
    let mode = t.audio_stream_mode_list.first()?;
    let audio = &t.audio_config_list.first()?.audio_config;
    let usable = audio.audio_type == "adpcm"
        && audio.sample_rate > 0
        && audio.length_per_encoder >= 2
        && audio.length_per_encoder % 2 == 0;
    usable.then(|| TalkConfig {
        version: "1.1".to_owned(),
        channel_id: channel,
        duplex: duplex.duplex.clone(),
        audio_stream_mode: mode.audio_stream_mode.clone(),
        audio_config: AudioConfig {
            priority: None,
            ..audio.clone()
        },
    })
}

/// The microphone side of one talk, run on its own thread.
struct Mic {
    /// The session this microphone belongs to.
    session: u64,
    /// The camera's sample rate.
    rate: u32,
    /// Samples per ADPCM block.
    block_samples: usize,
    stop: Arc<AtomicBool>,
    out: mpsc::Sender<Vec<u8>>,
    shared: Arc<Mutex<Shared>>,
    repaint: Repaint,
}

impl Mic {
    /// Open the default input and encode it until told to stop. `ready` says whether the
    /// microphone runs; nothing is sent to the camera unless it does.
    fn run(self, ready: oneshot::Sender<Result<(), String>>) {
        let (tx, rx) = sync_channel::<Vec<f32>>(QUEUED_BUFFERS);
        let stream_error: Arc<Mutex<Option<String>>> = Arc::default();
        let (stream, rate_in) = match open_input(tx, stream_error.clone()) {
            Ok(s) => s,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        if ready.send(Ok(())).is_err() {
            return;
        }
        let mut blocks = Blocks::new(rate_in, self.rate, self.block_samples);
        let mut heard = 0usize;
        let mut loud = false;
        let quiet_after = (QUIET_AFTER.as_secs_f64() * f64::from(rate_in)) as usize;
        let mut dropped = 0usize;
        while !self.stop.load(Ordering::Relaxed) {
            if let Some(e) = stream_error.lock().unwrap().take() {
                self.report_error(format!("microphone: {e}"));
                break;
            }
            let mono = match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            if !loud {
                loud = mono.iter().any(|s| *s != 0.0);
                heard += mono.len();
                if !loud && heard >= quiet_after {
                    self.shared.lock().unwrap().quiet_mic = true;
                    (self.repaint)();
                    heard = 0;
                }
                if loud {
                    self.shared.lock().unwrap().quiet_mic = false;
                }
            }
            for b in blocks.push(&mono) {
                match self.out.try_send(b) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => dropped += 1,
                    // The talk ended (an error, reported by its task).
                    Err(mpsc::error::TrySendError::Closed(_)) => return,
                }
            }
        }
        drop(stream);
        if let Some(b) = blocks.finish() {
            let _ = self.out.try_send(b);
        }
        if dropped > 0 {
            log::info!("talk: {dropped} blocks dropped (the network was behind)");
        }
    }

    /// An error with the talk still held: this session fails.
    fn report_error(&self, e: String) {
        self.shared.lock().unwrap().fail(self.session, e);
        (self.repaint)();
    }
}

/// Start the default input; its audio arrives on `tx` as mono f32 buffers. Returns the
/// stream (dropping it stops the microphone) and its sample rate.
fn open_input(
    tx: SyncSender<Vec<f32>>,
    error: Arc<Mutex<Option<String>>>,
) -> Result<(cpal::Stream, u32), String> {
    let host = cpal::default_host();
    let device = host.default_input_device().ok_or("no microphone found")?;
    let supported = device
        .default_input_config()
        .map_err(|e| format!("microphone: {e}"))?;
    let config = supported.config();
    let channels = usize::from(config.channels.max(1));
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, &config, channels, tx, error),
        SampleFormat::I16 => build::<i16>(&device, &config, channels, tx, error),
        SampleFormat::I32 => build::<i32>(&device, &config, channels, tx, error),
        SampleFormat::U16 => build::<u16>(&device, &config, channels, tx, error),
        SampleFormat::U8 => build::<u8>(&device, &config, channels, tx, error),
        other => {
            return Err(format!(
                "the microphone's sample format {other} isn't supported"
            ));
        }
    }
    .map_err(|e| format!("microphone: {e}"))?;
    stream.play().map_err(|e| format!("microphone: {e}"))?;
    Ok((stream, config.sample_rate))
}

fn build<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: usize,
    tx: SyncSender<Vec<f32>>,
    error: Arc<Mutex<Option<String>>>,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    device.build_input_stream(
        config,
        // The audio thread: only copy out, never wait (a full queue drops the buffer).
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            let _ = tx.try_send(downmix(data, channels));
        },
        move |e| *error.lock().unwrap() = Some(e.to_string()),
        None,
    )
}

/// Interleaved samples of `channels` channels to mono f32 (their average).
fn downmix<T>(data: &[T], channels: usize) -> Vec<f32>
where
    T: Sample,
    f32: FromSample<T>,
{
    let channels = channels.max(1);
    data.chunks(channels)
        .map(|frame| frame.iter().map(|s| s.to_sample::<f32>()).sum::<f32>() / frame.len() as f32)
        .collect()
}

/// Linear-interpolation resampler for a continuous mono stream fed in pieces.
///
/// No anti-alias filter: speech has little above the 8 kHz a 16 kHz camera keeps, and
/// this needs no new crate.
struct Resampler {
    /// Input samples per output sample.
    step: f64,
    /// Where the next output falls, in input samples from the start of the next piece
    /// (−1 is the last sample of the previous piece).
    pos: f64,
    /// The last sample of the previous piece.
    last: f32,
}

impl Resampler {
    fn new(rate_in: u32, rate_out: u32) -> Self {
        Self {
            step: f64::from(rate_in.max(1)) / f64::from(rate_out.max(1)),
            pos: 0.0,
            last: 0.0,
        }
    }

    fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let n = input.len() as f64;
        let at = |i: isize| -> f32 { if i < 0 { self.last } else { input[i as usize] } };
        // Each output needs the input sample after it, so stop one short of the end.
        while self.pos < n - 1.0 {
            let i = self.pos.floor();
            let frac = (self.pos - i) as f32;
            let (a, b) = (at(i as isize), at(i as isize + 1));
            out.push(a + (b - a) * frac);
            self.pos += self.step;
        }
        if let Some(&l) = input.last() {
            self.last = l;
            self.pos -= n;
        }
    }
}

/// Microphone audio in, ADPCM blocks of `block_samples` samples out.
struct Blocks {
    resampler: Resampler,
    encoder: AdpcmEncoder,
    block_samples: usize,
    resampled: Vec<f32>,
    pending: Vec<i16>,
}

impl Blocks {
    fn new(rate_in: u32, rate_out: u32, block_samples: usize) -> Self {
        Self {
            resampler: Resampler::new(rate_in, rate_out),
            encoder: AdpcmEncoder::default(),
            block_samples: block_samples.max(2),
            resampled: Vec::new(),
            pending: Vec::new(),
        }
    }

    /// Add mono samples at the microphone's rate; returns the blocks now complete.
    fn push(&mut self, mono: &[f32]) -> Vec<Vec<u8>> {
        self.resampled.clear();
        self.resampler.push(mono, &mut self.resampled);
        self.pending.extend(
            self.resampled
                .iter()
                .map(|s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16),
        );
        let mut out = Vec::new();
        while self.pending.len() >= self.block_samples {
            let block: Vec<i16> = self.pending.drain(..self.block_samples).collect();
            out.push(self.encoder.encode_block(&block));
        }
        out
    }

    /// The last, partial block filled out with silence (None when nothing is left), so
    /// the camera gets whole blocks only.
    fn finish(&mut self) -> Option<Vec<u8>> {
        if self.pending.is_empty() {
            return None;
        }
        self.pending.resize(self.block_samples, 0);
        let block = std::mem::take(&mut self.pending);
        Some(self.encoder.encode_block(&block))
    }
}

/// A change of the talk control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Start,
    Stop,
}

/// Hold to talk, without the audio: on while the control is held and drawn. After a
/// failure it stays off until the control is let go, so an error doesn't retry in a loop
/// under a held key.
#[derive(Debug, Default)]
pub struct Hold {
    on: bool,
    /// [`Hold::update`] was called since the last [`Hold::end_frame`].
    seen: bool,
    /// Failed while held: ignore the control until it is let go.
    latched: bool,
}

impl Hold {
    pub fn on(&self) -> bool {
        self.on
    }

    /// The control is drawn this frame; `held` is whether it is held.
    pub fn update(&mut self, held: bool) -> Option<Edge> {
        self.seen = true;
        if self.latched {
            self.latched = held;
            return None;
        }
        match (self.on, held) {
            (false, true) => {
                self.on = true;
                Some(Edge::Start)
            }
            (true, false) => {
                self.on = false;
                Some(Edge::Stop)
            }
            _ => None,
        }
    }

    /// Once per frame, before drawing: off when the control wasn't drawn last frame.
    pub fn end_frame(&mut self) -> Option<Edge> {
        let edge = (!self.seen && self.on).then(|| {
            self.on = false;
            Edge::Stop
        });
        if !self.seen {
            self.latched = false;
        }
        self.seen = false;
        edge
    }

    /// The talk failed: off, and stays off until the control is let go.
    pub fn fail(&mut self) -> Option<Edge> {
        self.latched = true;
        std::mem::take(&mut self.on).then_some(Edge::Stop)
    }
}

/// The mic button on the picture of the selected camera (lower left): whether it is
/// held down now.
pub fn mic_button(ui: &mut egui::Ui, tile: Rect, on_air: bool) -> bool {
    let size = 44.0;
    let r = Rect::from_min_size(
        egui::pos2(tile.min.x + 16.0, tile.max.y - size - 40.0),
        vec2(size, size),
    );
    let resp = ui
        .interact(r, Id::unique("talk-mic"), Sense::click_and_drag())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text("Hold to talk (or hold T)");
    let down = resp.is_pointer_button_down_on();
    let p = ui.painter();
    let fill = if on_air {
        ON_AIR
    } else if resp.hovered() {
        Color32::from_black_alpha(170)
    } else {
        Color32::from_black_alpha(110)
    };
    p.circle_filled(r.center(), size / 2.0, fill);
    // A microphone: a capsule, its cradle and a stand.
    let c = r.center();
    let ink = Color32::WHITE;
    p.rect_filled(
        Rect::from_center_size(c - vec2(0.0, 4.0), vec2(9.0, 15.0)),
        4.5,
        ink,
    );
    let stroke = Stroke::new(2.0, ink);
    let cradle: Vec<egui::Pos2> = (0..=12)
        .map(|i| {
            let a = std::f32::consts::PI * i as f32 / 12.0;
            c + vec2(-8.0 * a.cos(), 1.0 + 8.0 * a.sin())
        })
        .collect();
    p.add(egui::Shape::line(cradle, stroke));
    p.line_segment([c + vec2(0.0, 9.0), c + vec2(0.0, 13.0)], stroke);
    p.line_segment([c + vec2(-5.0, 13.0), c + vec2(5.0, 13.0)], stroke);
    down
}

/// The on-air state over the picture: a red outline and "● Talking".
pub fn on_air_overlay(ui: &egui::Ui, tile: Rect) {
    let p = ui.painter();
    p.rect_stroke(
        tile,
        0.0,
        Stroke::new(3.0, ON_AIR),
        egui::StrokeKind::Inside,
    );
    let at = tile.center_top() + vec2(0.0, 14.0);
    let font = FontId::proportional(15.0);
    let galley = p.layout_no_wrap("● Talking".to_owned(), font, Color32::WHITE);
    let bg = Rect::from_center_size(at + vec2(0.0, galley.size().y / 2.0), galley.size())
        .expand2(vec2(10.0, 4.0));
    p.rect_filled(bg, 6.0, ON_AIR);
    p.galley(
        Align2::CENTER_CENTER
            .align_size_within_rect(galley.size(), bg)
            .min,
        galley,
        Color32::WHITE,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use bc::bc::xml::{
        AbilityInfoSubModule, AbilityInfoToken, AudioConfigList, AudioStreamModeList, DuplexList,
    };

    #[test]
    fn hold_starts_on_press_and_stops_on_release() {
        let mut h = Hold::default();
        assert_eq!(h.update(false), None);
        assert_eq!(h.update(true), Some(Edge::Start));
        assert!(h.on());
        assert_eq!(h.end_frame(), None);
        assert_eq!(h.update(true), None);
        assert_eq!(h.end_frame(), None);
        assert_eq!(h.update(false), Some(Edge::Stop));
        assert!(!h.on());
    }

    #[test]
    fn hold_stops_when_the_control_is_no_longer_drawn() {
        // Leaving the view, Settings over it, or the window losing focus (the app
        // passes `held = false` then).
        let mut h = Hold::default();
        assert_eq!(h.update(true), Some(Edge::Start));
        assert_eq!(h.end_frame(), None);
        // Not drawn this frame.
        assert_eq!(h.end_frame(), Some(Edge::Stop));
        assert!(!h.on());
        assert_eq!(h.end_frame(), None);
        // Drawn again with the key still held: a new talk.
        assert_eq!(h.update(true), Some(Edge::Start));
    }

    #[test]
    fn hold_after_an_error_waits_for_a_release() {
        let mut h = Hold::default();
        assert_eq!(h.update(true), Some(Edge::Start));
        assert_eq!(h.fail(), Some(Edge::Stop));
        // Still held: no retry loop.
        assert_eq!(h.update(true), None);
        assert_eq!(h.update(true), None);
        assert!(!h.on());
        // Let go, then press again: a new try.
        assert_eq!(h.update(false), None);
        assert_eq!(h.update(true), Some(Edge::Start));
        // A failure while off changes nothing but the latch.
        let mut h = Hold::default();
        assert_eq!(h.fail(), None);
        assert_eq!(h.update(true), None);
    }

    #[test]
    fn a_talk_let_go_before_it_started_sends_nothing() {
        // The guard is signed out, so any attempt to connect would fail: a quiet Ok means
        // the talk gave up before touching the network, and the queued audio is dropped.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let guard = pipeline::LoginGuard::new(false);
        rt.block_on(guard.disconnect());
        let opts = LiveOpts {
            host: std::net::Ipv4Addr::new(192, 0, 2, 1).into(),
            port: 9000,
            user: "admin".into(),
            password: Arc::new(String::new()),
            channel: 0,
            stream: bc::bc_protocol::StreamKind::Sub,
            handle: None,
            guard,
        };
        let (tx, rx) = mpsc::channel(QUEUED_BLOCKS);
        tx.try_send(vec![0u8; 8]).unwrap();
        let released = Arc::new(AtomicBool::new(true));
        let config = talk_config(&ability("adpcm"), 0).unwrap();
        rt.block_on(stream(&opts, rx, config, released))
            .expect("nothing tried");
        assert!(tx.is_closed(), "the queued audio was dropped");
        // Still held: it does try (and fails here, signed out).
        let (_tx, rx) = mpsc::channel(QUEUED_BLOCKS);
        let config = talk_config(&ability("adpcm"), 0).unwrap();
        let held = Arc::new(AtomicBool::new(false));
        assert!(rt.block_on(stream(&opts, rx, config, held)).is_err());
    }

    #[test]
    fn an_old_talks_error_does_not_show_during_a_new_one() {
        let mut s = Shared {
            current: 2,
            ..Default::default()
        };
        s.fail(1, "old".into());
        assert_eq!((s.error.as_deref(), s.failed), (None, None));
        s.fail(2, "now".into());
        assert_eq!((s.error.as_deref(), s.failed), (Some("now"), Some(2)));
    }

    #[test]
    fn a_fake_talk_goes_on_air_with_nothing_behind_it() {
        let repaint: Repaint = Arc::new(|| {});
        let mut t = Talk::fake(repaint.clone(), "file:a".into(), false);
        assert!(t.available());
        assert!(!t.on_air());
        t.hold(true);
        assert!(t.on_air());
        assert!(t.session.is_none(), "no microphone, no network");
        t.hold(false);
        assert!(!t.on_air());
        // `on-air`: shown held without anything held.
        let mut t = Talk::fake(repaint, "file:a".into(), true);
        t.hold(false);
        assert!(t.on_air());
    }

    #[test]
    fn downmix_averages_the_channels() {
        assert_eq!(downmix(&[0.5f32, -0.5, 1.0, 0.0], 2), vec![0.0, 0.5]);
        assert_eq!(downmix(&[i16::MAX, i16::MAX], 1).len(), 2);
        assert_eq!(downmix(&[0.25f32], 0), vec![0.25]);
    }

    #[test]
    fn resampler_keeps_the_rate_and_the_shape_across_pieces() {
        let rate_in = 48_000.0f32;
        let sine = |i: usize, rate: f32| (i as f32 * 440.0 / rate * std::f32::consts::TAU).sin();
        let input: Vec<f32> = (0..48_000).map(|i| sine(i, rate_in)).collect();
        let mut r = Resampler::new(48_000, 16_000);
        let mut out = Vec::new();
        // Odd piece sizes, as audio callbacks deliver them.
        for piece in input.chunks(441) {
            r.push(piece, &mut out);
        }
        assert!(
            (out.len() as i64 - 16_000).abs() <= 1,
            "{} samples",
            out.len()
        );
        let worst = out
            .iter()
            .enumerate()
            .map(|(i, s)| (s - sine(i, 16_000.0)).abs())
            .fold(0.0f32, f32::max);
        assert!(worst < 1e-3, "worst error {worst}");

        // 44.1 kHz to 16 kHz, and a constant stays constant.
        let mut r = Resampler::new(44_100, 16_000);
        let mut out = Vec::new();
        for _ in 0..10 {
            r.push(&[0.5; 4410], &mut out);
        }
        assert!(
            (out.len() as i64 - 16_000).abs() <= 1,
            "{} samples",
            out.len()
        );
        assert!(out.iter().skip(1).all(|s| (s - 0.5).abs() < 1e-6));
    }

    #[test]
    fn blocks_are_whole_and_the_tail_is_padded() {
        // 48 kHz in, 16 kHz out, 1024 samples (516 bytes) per block.
        let mut b = Blocks::new(48_000, 16_000, 1024);
        let mut blocks = Vec::new();
        for _ in 0..10 {
            blocks.extend(b.push(&[0.1; 480])); // 10 ms each
        }
        // 100 ms = 1600 samples: one whole block, 576 waiting.
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].len(), 516);
        let tail = b.finish().expect("a partial block");
        assert_eq!(tail.len(), 516);
        assert_eq!(b.finish(), None);
    }

    fn ability(audio_type: &str) -> TalkAbility {
        TalkAbility {
            version: "1.1".into(),
            duplex_list: vec![DuplexList {
                duplex: "FDX".into(),
            }],
            audio_stream_mode_list: vec![AudioStreamModeList {
                audio_stream_mode: "followVideoStream".into(),
            }],
            audio_config_list: vec![AudioConfigList {
                audio_config: AudioConfig {
                    priority: Some(0),
                    audio_type: audio_type.into(),
                    sample_rate: 16000,
                    sample_precision: 16,
                    length_per_encoder: 1024,
                    sound_track: "mono".into(),
                },
            }],
        }
    }

    #[test]
    fn talk_config_takes_the_first_offer_for_our_channel() {
        let c = talk_config(&ability("adpcm"), 3).expect("usable");
        assert_eq!(c.channel_id, 3);
        assert_eq!(
            (c.duplex.as_str(), c.audio_config.sample_rate),
            ("FDX", 16000)
        );
        assert_eq!(c.audio_config.priority, None);
        assert!(talk_config(&ability("aac"), 3).is_none());
        let mut a = ability("adpcm");
        a.audio_config_list.clear();
        assert!(talk_config(&a, 0).is_none());
    }

    #[test]
    fn talk_listing_reads_the_ability_for_the_channel() {
        let token = |channel: Option<u8>, value: &str| AbilityInfoToken {
            sub_module: vec![AbilityInfoSubModule {
                channel_id: channel,
                ability_value: value.into(),
            }],
        };
        let mut info = AbilityInfo::default();
        assert_eq!(
            talk_listing(&info, 0, false),
            Listing::Absent,
            "the E1 Pro: ask"
        );
        info.video = Some(token(Some(1), "osd_rw, two_way_audio_rw"));
        assert_eq!(talk_listing(&info, 1, false), Listing::ReadWrite);
        assert_eq!(
            talk_listing(&info, 0, false),
            Listing::Absent,
            "another channel's entry says nothing about 0"
        );
        info.video = Some(token(Some(0), "two_way_audio_ro"));
        assert_eq!(
            talk_listing(&info, 0, false),
            Listing::ReadOnly,
            "read-only can't talk"
        );
        assert_eq!(talk_listing(&info, 1, false), Listing::Absent);
        info.system = Some(token(None, "two_way_audio_rw"));
        assert_eq!(
            talk_listing(&info, 0, false),
            Listing::ReadWrite,
            "a single camera's entry has no channel"
        );
    }

    #[test]
    fn a_recorder_channel_needs_its_own_two_way_audio_entry() {
        let token = |channel: Option<u8>, value: &str| AbilityInfoToken {
            sub_module: vec![AbilityInfoSubModule {
                channel_id: channel,
                ability_value: value.into(),
            }],
        };
        let mut info = AbilityInfo {
            system: Some(token(None, "two_way_audio_rw")),
            ..Default::default()
        };
        assert_eq!(
            talk_listing(&info, 2, true),
            Listing::Absent,
            "a channel-less entry isn't this channel's"
        );
        info.video = Some(token(Some(1), "two_way_audio_rw"));
        assert_eq!(talk_listing(&info, 2, true), Listing::Absent);
        assert_eq!(talk_listing(&info, 1, true), Listing::ReadWrite);
        info.video = Some(token(Some(2), "two_way_audio_ro"));
        assert_eq!(talk_listing(&info, 2, true), Listing::ReadOnly);
    }
}
