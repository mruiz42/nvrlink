//! Video pipelines: a source (recorded file replay, or a live NVR channel over the
//! port-9000 protocol) feeding access units to a decode thread, which publishes the
//! latest decoded frame for its tile.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bc::bc_protocol::{
    BcCamera, BcCameraOpt, ConnectionProtocol, Credentials, DiscoveryMethods, StreamKind,
};
use bc::bcmedia::model::{BcMedia, VideoType};
use video::{AudioCodec, Codec, Decoder, Frame, HwMode, sniff_codec};

use crate::audio::Feed;
use crate::event_clips::Pick;

mod from_disk;

/// One encoded access unit (a whole I- or P-frame).
pub struct Au {
    pub data: Vec<u8>,
    pub key: bool,
    pub codec: Option<Codec>,
    pub pts_us: Option<i64>,
    /// Playback: device-local time of this frame in ms (see `clock`), reported when it
    /// is shown.
    pub pos: Option<i64>,
    /// Playback: decoded for the frames after it, but not shown.
    pub hidden: bool,
    /// Set for camera audio (playback sends it through the decode queue to keep it in
    /// step with the paced video); `key` and `codec` don't apply then.
    pub audio: Option<AudioCodec>,
}

#[derive(Clone, Default)]
pub struct TileStatus {
    pub state: String,
    pub error: Option<String>,
    pub codec: Option<&'static str>,
    /// "VA-API", "VideoToolbox", … or "software", from the last decoded frame.
    pub backend: Option<&'static str>,
    pub res: Option<(u32, u32)>,
    pub fps: f32,
    /// Seconds spent decoding per second (0.1 = a tenth of one core), updated with `fps`.
    pub decode_load: f32,
    /// Playback: device-local time (seconds, see `clock`) of the newest frame.
    pub pos: Option<i64>,
    /// What the device agreed to at login.
    pub encryption: Option<bc::bc_protocol::Encryption>,
    /// Waiting to try again after `error`.
    pub retry: Option<Retry>,
    /// Playback: nothing to show at the time the other cameras play.
    pub gap: Option<Gap>,
    /// Playback: what plays comes from this computer's disk, not from the recorder.
    pub from_disk: bool,
}

/// Why a playback tile has nothing to show right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gap {
    /// Its next footage starts then (display seconds).
    Until(i64),
    /// It has no later footage.
    Over,
}

/// What a playback tile knows of its next picture (positions in display ms), so that the
/// shared clock can skip a time none of the tiles has footage for.
#[derive(Default)]
struct Ahead {
    /// The decoder holds this frame, waiting for its turn.
    frame: Option<i64>,
    /// The reader waits with the recording that starts at `.0`. The frames it read before
    /// end at `.1`.
    clip: Option<(i64, Option<i64>)>,
    /// Nothing more will come (unless the user presses Retry).
    over: bool,
}

/// A tile's next picture, as far as the clock is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    /// It may come any moment: playing, or still loading.
    Soon,
    At(i64),
    Never,
}

/// A pipeline waiting before its next connection attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retry {
    /// When the next attempt starts by itself; `None`: only when the user asks.
    pub at: Option<Instant>,
    /// Number of the next attempt (2 after the first failure).
    pub attempt: u32,
}

/// Longest wait between live reconnection attempts.
const LIVE_MAX_BACKOFF: Duration = Duration::from_secs(15);

/// The wait after `d` when reconnecting live: doubling, at most [`LIVE_MAX_BACKOFF`].
fn next_backoff(d: Duration) -> Duration {
    (d * 2).min(LIVE_MAX_BACKOFF)
}

/// Lock `m`, even if a panicking decode thread poisoned it: the data behind these locks
/// stays consistent (plain values replaced whole), and the UI must keep drawing.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// State shared between a tile's pipeline threads and the UI.
pub struct Tile {
    pub id: u64,
    pub name: String,
    latest: Mutex<Option<Arc<Frame>>>,
    status: Mutex<TileStatus>,
    /// Set once by [`Tile::stop`]. A watch (not just a flag) so network waits can end the
    /// moment it is set; `wait_for` sees a value set before it was called, so no stop is
    /// missed.
    stop: tokio::sync::watch::Sender<bool>,
    /// Decode threads still running (and holding a decoder). A restarted decoder starts
    /// before the old thread has quite finished, hence a count, not a flag.
    decoders: AtomicUsize,
    /// Media bytes received from the device (video + audio), for the bandwidth readout.
    bytes: AtomicU64,
    /// The user pressed Retry: cut the wait before the next attempt short.
    retry_now: tokio::sync::Notify,
    /// Where this camera's sound goes while it is the one heard.
    audio: Mutex<Option<Feed>>,
    /// The camera has sent audio (some have the microphone off).
    has_audio: AtomicBool,
    /// Playback fell too far behind the shared clock: the reader should start again at
    /// the clock's position.
    behind: AtomicBool,
    /// What the playback clock needs to know of the next picture.
    ahead: Mutex<Ahead>,
    /// The AI-label capture's copy of the newest frame (see [`Tile::tap`]). Kept apart from
    /// `latest`, which the renderer empties.
    tap: Mutex<Option<(u64, Arc<Frame>)>>,
    /// How many captures want frames now; the decoder stores into `tap` only while above 0.
    tap_wanted: AtomicUsize,
    /// Frames stored into `tap` so far (numbers them).
    tap_seq: AtomicU64,
    /// The last few frames, half a second apart, kept for the AI labels' "before the
    /// event" pictures. Filled only while `preroll_on`.
    preroll: Mutex<PreRoll>,
    preroll_on: AtomicBool,
}

/// Frames kept in a tile's pre-event ring.
pub const PREROLL_FRAMES: usize = 3;
/// Least time between two kept pre-event frames.
pub const PREROLL_STEP: Duration = Duration::from_millis(500);
/// Most bytes a tile's pre-event ring holds (a 4K frame alone is 12 MB, so 4K cameras keep
/// one).
pub const PREROLL_BYTES: usize = 24_000_000;

/// Bytes of a decoded frame's pixel data.
pub fn frame_bytes(f: &Frame) -> usize {
    f.y.len() + f.uv.len()
}

/// The newest few frames at least [`PREROLL_STEP`] apart, within [`PREROLL_FRAMES`] and
/// [`PREROLL_BYTES`]. Pure (the clock is passed in) so it is unit tested. The newest frame
/// is always kept, even if alone it is over the byte cap.
#[derive(Default)]
pub struct PreRoll {
    frames: VecDeque<(Instant, Arc<Frame>)>,
    bytes: usize,
}

impl PreRoll {
    /// Offers a decoded frame seen at `now`; kept if the last kept one is old enough.
    pub fn offer(&mut self, now: Instant, frame: &Arc<Frame>) {
        if let Some((last, _)) = self.frames.back()
            && now.saturating_duration_since(*last) < PREROLL_STEP
        {
            return;
        }
        self.bytes += frame_bytes(frame);
        self.frames.push_back((now, frame.clone()));
        while self.frames.len() > PREROLL_FRAMES
            || (self.bytes > PREROLL_BYTES && self.frames.len() > 1)
        {
            if let Some((_, old)) = self.frames.pop_front() {
                self.bytes -= frame_bytes(&old);
            }
        }
    }

    /// The kept frames, oldest first.
    pub fn frames(&self) -> Vec<(Instant, Arc<Frame>)> {
        self.frames.iter().cloned().collect()
    }

    /// Drops everything (the ring was turned off).
    pub fn clear(&mut self) {
        self.frames.clear();
        self.bytes = 0;
    }
}

impl Tile {
    pub fn new(id: u64, name: String) -> Arc<Self> {
        Arc::new(Self {
            id,
            name,
            latest: Mutex::new(None),
            status: Mutex::new(TileStatus {
                state: "starting…".into(),
                ..Default::default()
            }),
            stop: tokio::sync::watch::Sender::new(false),
            decoders: AtomicUsize::new(0),
            bytes: AtomicU64::new(0),
            retry_now: tokio::sync::Notify::new(),
            audio: Mutex::new(None),
            has_audio: AtomicBool::new(false),
            behind: AtomicBool::new(false),
            ahead: Mutex::new(Ahead::default()),
            tap: Mutex::new(None),
            tap_wanted: AtomicUsize::new(0),
            tap_seq: AtomicU64::new(0),
            preroll: Mutex::new(PreRoll::default()),
            preroll_on: AtomicBool::new(false),
        })
    }
    /// Make this camera heard (`Some`) or not.
    pub fn set_audio(&self, feed: Option<Feed>) {
        *lock(&self.audio) = feed;
    }
    pub fn audible(&self) -> bool {
        lock(&self.audio).is_some()
    }
    /// Whether the camera has sent any audio so far.
    pub fn has_audio(&self) -> bool {
        self.has_audio.load(Ordering::Relaxed)
    }
    /// Note that audio arrived, and play it if this camera is the one heard.
    fn hear(&self, codec: AudioCodec, data: Vec<u8>) {
        self.has_audio.store(true, Ordering::Relaxed);
        if let Some(f) = &*lock(&self.audio) {
            f.send(codec, data);
        }
    }
    /// Try to connect again now instead of waiting (the tile's Retry button).
    pub fn retry_now(&self) {
        if lock(&self.status).retry.is_some() {
            self.retry_now.notify_one();
        }
    }
    /// Show `retry` and wait for it: until its time, the user's Retry, or the tile
    /// stopping (then false).
    async fn wait_retry(&self, retry: Retry) -> bool {
        // A click that came just after the last wait ended must not cut this one short.
        tokio::select! {
            biased;
            _ = self.retry_now.notified() => {}
            _ = std::future::ready(()) => {}
        }
        lock(&self.status).retry = Some(retry);
        let due = async {
            match retry.at {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        let go = tokio::select! {
            biased;
            _ = self.until_stopped() => false,
            _ = self.retry_now.notified() => !self.stopped(),
            _ = due => true,
        };
        lock(&self.status).retry = None;
        go
    }
    /// Media bytes received so far.
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }
    fn count(&self, m: &BcMedia) {
        let n = match m {
            BcMedia::Iframe(f) => f.data.len(),
            BcMedia::Pframe(f) => f.data.len(),
            BcMedia::Aac(a) => a.data.len(),
            BcMedia::Adpcm(a) => a.data.len(),
            _ => 0,
        };
        self.bytes.fetch_add(n as u64, Ordering::Relaxed);
    }
    /// Whether no decode thread is running (after [`Tile::stop`]: they have finished and
    /// released their decoders).
    pub fn decoder_done(&self) -> bool {
        self.decoders.load(Ordering::Acquire) == 0
    }
    /// Pretends `n` decode threads run, for tests of what waits on [`Tile::decoder_done`].
    #[cfg(test)]
    pub fn set_decoders_for_test(&self, n: usize) {
        self.decoders.store(n, Ordering::Release);
    }
    /// Starts handing out this tile's decoded frames to a capture (the AI labels, #11). The
    /// frame is the decoder's own `Arc`, so nothing is copied; while no tap exists the decoder
    /// does no extra work. Dropping the [`Tap`] ends it.
    pub fn tap(self: &Arc<Self>) -> Tap {
        self.tap_wanted.fetch_add(1, Ordering::AcqRel);
        // A frame the decoder stores after an earlier tap ended is older than this tap.
        let floor = self.tap_seq.load(Ordering::Acquire);
        Tap {
            tile: self.clone(),
            floor,
        }
    }
    /// The decoder's side of [`Tile::tap`]: keeps `frame` for the captures, if any want it.
    /// Numbered and stored under the lock that [`Tap`]'s drop clears with, so a frame can't
    /// land after the clear unless a new tap exists.
    fn offer_tap(&self, frame: &Arc<Frame>) {
        let mut slot = lock(&self.tap);
        if self.tap_wanted.load(Ordering::Acquire) > 0 {
            let seq = self.tap_seq.fetch_add(1, Ordering::AcqRel) + 1;
            *slot = Some((seq, frame.clone()));
        }
    }
    /// Turns the pre-event ring on or off; turning it off frees its frames. Cheap when
    /// unchanged, so it can be called every UI frame.
    pub fn set_preroll(&self, on: bool) {
        if self.preroll_on.swap(on, Ordering::AcqRel) && !on {
            lock(&self.preroll).clear();
        }
    }
    /// The kept pre-event frames with the time each was decoded, oldest first.
    pub fn preroll(&self) -> Vec<(Instant, Arc<Frame>)> {
        lock(&self.preroll).frames()
    }
    /// The decoder's side of [`Tile::set_preroll`]. The flag is re-read under the ring's
    /// lock, which `set_preroll(false)` also takes to clear, so no frame lands after a clear.
    fn offer_preroll(&self, frame: &Arc<Frame>) {
        if self.preroll_on.load(Ordering::Acquire) {
            let mut ring = lock(&self.preroll);
            if self.preroll_on.load(Ordering::Acquire) {
                ring.offer(Instant::now(), frame);
            }
        }
    }
    /// The newest frame not yet handed to the renderer, if any.
    pub fn take_frame(&self) -> Option<Arc<Frame>> {
        lock(&self.latest).take()
    }
    pub fn status(&self) -> TileStatus {
        lock(&self.status).clone()
    }
    /// Stop the tile's pipeline: its network waits end at once, its decode thread soon.
    pub fn stop(&self) {
        self.stop.send_replace(true);
    }
    pub(crate) fn stopped(&self) -> bool {
        *self.stop.borrow()
    }
    #[cfg(test)]
    pub fn set_bytes(&self, bytes: u64) {
        self.bytes.store(bytes, Ordering::Relaxed);
    }
    /// Resolves once the tile is stopped (at once if it already is).
    async fn until_stopped(&self) {
        let mut rx = self.stop.subscribe();
        // The sender lives in `self`, so the channel never closes while this waits.
        let _ = rx.wait_for(|&s| s).await;
    }
    fn set_state(&self, state: impl Into<String>) {
        let mut s = lock(&self.status);
        s.state = state.into();
        s.error = None;
        s.retry = None;
    }
    fn set_encryption(&self, e: bc::bc_protocol::Encryption) {
        lock(&self.status).encryption = Some(e);
    }
    fn set_error(&self, err: impl Into<String>) {
        lock(&self.status).error = Some(err.into());
    }
    fn set_gap(&self, gap: Option<Gap>) {
        lock(&self.status).gap = gap;
    }
    /// Its next picture, with the playback clock at `clock_ms`.
    fn next_picture(&self, clock_ms: i64) -> Next {
        // The decoder may lag the clock this much, and keep the very last frames to itself.
        const LAG_MS: i64 = BEHIND_MS;
        const KEPT_MS: i64 = 1_500;
        let shown = lock(&self.status).pos.map(|p| p * 1000);
        let a = lock(&self.ahead);
        match *a {
            Ahead { frame: Some(p), .. } => Next::At(p),
            Ahead {
                clip: Some((start, read_to)),
                ..
            } => {
                // What was read before must have been shown first.
                let done = read_to.is_none_or(|end| {
                    clock_ms >= end + LAG_MS || shown.is_some_and(|s| s + KEPT_MS >= end)
                });
                if done { Next::At(start) } else { Next::Soon }
            }
            // The decoder ends once it has shown what it was given.
            Ahead { over: true, .. } if self.decoder_done() => Next::Never,
            _ => Next::Soon,
        }
    }
}

/// A running capture's view of a tile's frames; see [`Tile::tap`].
pub struct Tap {
    tile: Arc<Tile>,
    /// `tap_seq` when the tap began: frames numbered at or below it are not this tap's.
    floor: u64,
}

impl Tap {
    /// The newest frame decoded since the tap began, with a number that grows by one per frame
    /// stored (so a caller can tell a new frame from the one it saw).
    pub fn latest(&self) -> Option<(u64, Arc<Frame>)> {
        lock(&self.tile.tap)
            .clone()
            .filter(|(seq, _)| *seq > self.floor)
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        if self.tile.tap_wanted.fetch_sub(1, Ordering::AcqRel) == 1 {
            *lock(&self.tile.tap) = None; // don't keep a 4K frame alive for nothing
        }
    }
}

/// First preview handle of the AI labels' own sub-stream fetches (plus the channel). Main
/// uses 0+ch, Sub 256+ch and Extern 1024+ch (see `bc` `start_video_with_handle`), and an
/// NVR treats a second preview with a used handle as replacing the first, so this range
/// must stay clear of those.
pub const HEADLESS_HANDLE_BASE: u32 = 1536;

#[derive(Clone)]
pub struct LiveOpts {
    pub host: IpAddr,
    pub port: u16,
    pub user: String,
    pub password: Arc<String>,
    pub channel: u8,
    pub stream: StreamKind,
    /// An explicit preview handle, or `None` for the stream's usual one (see
    /// [`HEADLESS_HANDLE_BASE`]).
    pub handle: Option<u32>,
    /// Shared by everything of one signed-in session (it holds the connection).
    pub guard: Arc<LoginGuard>,
}

/// The one connection of a signed-in session, shared by every tile and query.
///
/// Recorders accept only a few connections in total (7 on the test NVR, counting every
/// app and device), so each tile having its own soon gets refused. Instead the session
/// signs in once and hands out per-channel views of that connection
/// (`BcCamera::for_channel`); it reconnects when the connection is gone.
///
/// Once the device has rejected the password nothing tries again: Reolink devices lock the
/// account after a few wrong attempts.
pub struct LoginGuard {
    /// Locked while connecting, so only one sign-in happens at a time.
    conn: tokio::sync::Mutex<Option<Arc<BcCamera>>>,
    rejected: AtomicBool,
    /// The app signed out: nothing connects again.
    closed: AtomicBool,
    /// A stream failed: check the connection still answers before handing it out again
    /// (a network drop can leave a socket half-open, never reported as closed).
    suspect: AtomicBool,
    /// Held while setting up a playback (search, then seek / open / play): the recorder
    /// keeps that state per connection, so set-ups interleaved on the shared connection
    /// leave only one playback working.
    replay_turn: tokio::sync::Mutex<()>,
    /// Held while downloading a recording: an NVR does one at a time, whatever the channel.
    download_turn: tokio::sync::Mutex<()>,
    /// The device's UTC offset in seconds (read at sign-in; `i64::MIN` until then).
    offset: std::sync::atomic::AtomicI64,
    /// Setting the device's clock changed `offset` (see [`clock_was_set`]).
    offset_moved: AtomicBool,
    /// The device's clock was set (see [`clock_was_set`]).
    clock_set: AtomicBool,
    /// Accept a device that doesn't agree to AES (`--allow-unencrypted`, or the device's
    /// exception). Atomic so Remove exception can revoke it for a running session's later
    /// reconnects (see `require_aes`).
    allow_weak: AtomicBool,
    /// A sign-in of this session stopped because the device refused AES (the app offers
    /// connecting without it).
    refused_encryption: AtomicBool,
    /// What the device agreed to at its last sign-in (`None` before one), for Settings →
    /// Devices. A plain mutex: the UI reads it without touching the connection lock.
    encryption: Mutex<Option<bc::bc_protocol::Encryption>>,
}

impl LoginGuard {
    pub fn new(allow_weak: bool) -> Arc<Self> {
        Arc::new(Self {
            conn: tokio::sync::Mutex::new(None),
            rejected: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            suspect: AtomicBool::new(false),
            replay_turn: tokio::sync::Mutex::new(()),
            download_turn: tokio::sync::Mutex::new(()),
            offset: std::sync::atomic::AtomicI64::new(i64::MIN),
            offset_moved: AtomicBool::new(false),
            clock_set: AtomicBool::new(false),
            allow_weak: AtomicBool::new(allow_weak),
            refused_encryption: AtomicBool::new(false),
            encryption: Mutex::new(None),
        })
    }
    /// What the device agreed to at its last sign-in, if it has signed in.
    pub fn encryption(&self) -> Option<bc::bc_protocol::Encryption> {
        *lock(&self.encryption)
    }
    /// Record what the device agreed to at sign-in.
    pub fn note_encryption(&self, e: bc::bc_protocol::Encryption) {
        *lock(&self.encryption) = Some(e);
    }
    /// Whether a sign-in through this guard may accept a device that won't encrypt.
    pub fn allows_weak(&self) -> bool {
        self.allow_weak.load(Ordering::Relaxed)
    }
    /// From now on every sign-in through this guard requires AES (Remove exception on a
    /// session that is encrypted: it stays, but must not downgrade on a reconnect).
    pub fn require_aes(&self) {
        self.allow_weak.store(false, Ordering::Relaxed);
    }
    /// A sign-in stopped because the device refused AES: sign in again (with the offer).
    pub fn refused_encryption(&self) -> bool {
        self.refused_encryption.load(Ordering::Relaxed)
    }
    /// The device rejected the user name or password: sign in again.
    pub fn rejected(&self) -> bool {
        self.rejected.load(Ordering::Relaxed)
    }
    /// The device's UTC offset in seconds, once read.
    pub fn offset(&self) -> Option<i64> {
        Some(self.offset.load(Ordering::Relaxed)).filter(|&o| o != i64::MIN)
    }
    #[cfg(test)]
    pub fn set_offset(&self, offset: i64) {
        self.offset.store(offset, Ordering::Relaxed);
    }
    /// Whether the offset moved because the clock was set, once per time: what was worked
    /// out with the old one is wrong now.
    pub fn take_offset_moved(&self) -> bool {
        self.offset_moved.swap(false, Ordering::Relaxed)
    }
    /// Whether the clock was set, once per time: its recordings may carry times that older
    /// footage has too.
    pub fn take_clock_set(&self) -> bool {
        self.clock_set.swap(false, Ordering::Relaxed)
    }
    /// Take the session's turn to download a recording (see `download_turn`).
    pub async fn download_turn(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.download_turn.lock().await
    }
    /// Both turns a download needs, if nobody has or waits for either: for what may wait.
    pub fn try_download_turns(
        &self,
    ) -> Option<(
        tokio::sync::MutexGuard<'_, ()>,
        tokio::sync::MutexGuard<'_, ()>,
    )> {
        let download = self.download_turn.try_lock().ok()?;
        Some((download, self.replay_turn.try_lock().ok()?))
    }
    /// Take the session's turn to set up a playback or search recordings (see
    /// `replay_turn`).
    pub async fn replay_turn(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.replay_turn.lock().await
    }
    /// Something on the connection failed: verify it before it is used again.
    pub fn suspect(&self) {
        self.suspect.store(true, Ordering::Relaxed);
    }
    /// Sign out and close the session's connection (signing out of the app). Nothing
    /// connects through this guard afterwards.
    ///
    /// Waits at most [`DISCONNECT_LOCK_WAIT`] for the connection: a sign-in under way can
    /// hold it for tens of seconds, and sign-out and quit mustn't hang on it. That
    /// sign-in then closes its own connection when it finishes (see [`connect`]).
    pub async fn disconnect(&self) {
        self.disconnect_within(DISCONNECT_LOCK_WAIT).await;
    }

    async fn disconnect_within(&self, wait: Duration) {
        self.closed.store(true, Ordering::Relaxed);
        let Ok(mut conn) = tokio::time::timeout(wait, self.conn.lock()).await else {
            log::info!("signing out while a sign-in is under way; it closes when done");
            return;
        };
        if let Some(cam) = conn.take() {
            drop(conn);
            close(&cam).await;
        }
    }
}

/// How long signing out waits for the connection lock (see [`LoginGuard::disconnect`]).
const DISCONNECT_LOCK_WAIT: Duration = Duration::from_secs(3);

/// Sign out of `cam` (briefly: the device may be gone) and close its connection.
async fn close(cam: &BcCamera) {
    let _ = tokio::time::timeout(Duration::from_secs(2), cam.logout()).await;
    let _ = cam.shutdown().await;
}

/// Error marker: the app signed out (nothing should retry).
#[derive(Debug)]
pub struct SignedOut;

impl std::fmt::Display for SignedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("signed out")
    }
}

impl std::error::Error for SignedOut {}

/// Error marker: the device rejected the user name or password.
#[derive(Debug)]
pub struct Rejected;

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the device rejected the user name or password")
    }
}

impl std::error::Error for Rejected {}

/// Error marker: the device would not use AES, so the session was abandoned.
#[derive(Debug)]
pub struct Unencrypted;

impl std::fmt::Display for Unencrypted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the device did not agree to an encrypted connection")
    }
}

impl std::error::Error for Unencrypted {}

/// Whether video crosses the network encrypted. Only `FullAes` covers media: under plain
/// `Aes` bc decrypts message bodies only, so the video is in the clear. bc's `is_strong`
/// (any AES) stays as it is because the login downgrade rule depends on it.
pub fn video_encrypted(e: bc::bc_protocol::Encryption) -> bool {
    matches!(e, bc::bc_protocol::Encryption::FullAes)
}

/// Whether `e` means "stop trying": the password was rejected or encryption refused.
pub fn is_fatal(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Rejected>().is_some()
        || e.downcast_ref::<Unencrypted>().is_some()
        || e.downcast_ref::<SignedOut>().is_some()
}

/// Playback of recordings from `from` (device-local seconds, see `clock`).
#[derive(Clone)]
pub struct ReplayOpts {
    pub live: LiveOpts,
    pub from: i64,
    pub speed: u32,
    /// Shared by every tile of this playback run, so they show the same moment.
    pub clock: Arc<PlayClock>,
    /// The event that was picked, when its clip is on this computer: played from there first.
    pub disk: Option<Pick>,
}

#[derive(Clone)]
pub enum Source {
    /// Replay a recording made by nvrlink-probe (`<name>.h264` + `<name>_index.jsonl`).
    File {
        es: PathBuf,
        index: PathBuf,
        codec: Codec,
    },
    Live(LiveOpts),
    Replay(ReplayOpts),
}

pub type Repaint = Arc<dyn Fn() + Send + Sync>;

/// The queue into a running decode thread, and word of that thread ending.
struct DecoderLink {
    tx: SyncSender<Au>,
    /// Resolves (with an error) when the decode thread has ended, however it ended. Never
    /// polled again after that: the pipeline replaces the whole link.
    exited: tokio::sync::oneshot::Receiver<()>,
}

/// Starts a new decode thread for a tile (the first one, or after one died).
type NewDecoder = Box<dyn Fn() -> DecoderLink + Send + Sync>;

/// Shown when a tile's decode thread ended while the tile was still wanted.
const DECODER_STOPPED: &str = "decoder stopped";

/// Start a decode thread running `body` on a queue `depth` frames deep.
///
/// A panic in `body` (a decoder bug, say) is caught here: it is logged and shown on the
/// tile, and the pipeline notices through [`DecoderLink::exited`] and starts a new one.
fn start_decoder(
    tile: &Arc<Tile>,
    depth: usize,
    body: impl FnOnce(&Tile, Receiver<Au>) + Send + 'static,
) -> DecoderLink {
    let (tx, rx) = sync_channel::<Au>(depth);
    let (exited_tx, exited) = tokio::sync::oneshot::channel::<()>();
    let tile = tile.clone();
    tile.decoders.fetch_add(1, Ordering::AcqRel);
    std::thread::Builder::new()
        .name(format!("decode-{}", tile.id))
        .spawn(move || {
            // The panic hook has already logged the panic itself, with a backtrace.
            if catch_unwind(AssertUnwindSafe(|| body(&tile, rx))).is_err() && !tile.stopped() {
                log::error!("tile {} {}: the decoder stopped", tile.id, tile.name);
                tile.set_error(DECODER_STOPPED);
            }
            tile.decoders.fetch_sub(1, Ordering::AcqRel);
            drop(exited_tx);
        })
        .expect("spawn decode thread");
    DecoderLink { tx, exited }
}

pub fn spawn(
    tile: Arc<Tile>,
    source: Source,
    hw: HwMode,
    repaint: Repaint,
    rt: &tokio::runtime::Handle,
) {
    // Live: a small queue, so it shows the newest picture, never a backlog. Playback: the
    // recorder sends recordings in bursts, ahead of when they're shown; the reader keeps
    // them in its own backlog (it must never wait: it shares one connection with every
    // other stream).
    let depth = match &source {
        // Playback keeps its burst in the reader's backlog (see `Backlog`).
        Source::Replay(_) => 32,
        _ => 8,
    };
    // The recorder sends playback in bursts; show those frames at their own pace.
    // (Live view is shown as it arrives, and file replays are paced when read.)
    let clock = match &source {
        Source::Replay(o) => Some(o.clock.clone()),
        _ => None,
    };
    let new_decoder: NewDecoder = {
        let tile = tile.clone();
        Box::new(move || {
            let (repaint, clock) = (repaint.clone(), clock.clone());
            start_decoder(&tile, depth, move |t, rx| {
                decode_loop(t, rx, hw, &repaint, clock)
            })
        })
    };
    match source {
        Source::File { es, index, codec } => {
            let tx = new_decoder().tx;
            std::thread::Builder::new()
                .name(format!("file-{}", tile.id))
                .spawn(move || {
                    if let Err(e) = file_loop(&tile, &tx, &es, &index, codec) {
                        tile.set_error(format!("{e:#}"));
                    }
                })
                .expect("spawn file thread");
        }
        Source::Live(opts) => {
            rt.spawn(live_loop(tile, opts, new_decoder));
        }
        Source::Replay(opts) => {
            rt.spawn(replay_loop(tile, opts, new_decoder));
        }
    }
}

/// The presentation clock of one playback run, shared by all its tiles so they show the
/// same moment. Positions are device-local milliseconds. The first frame any tile shows
/// starts it; from then on a frame is shown when the clock reaches its position, so a
/// tile whose frames arrive late catches up instead of drifting behind the others.
///
/// Which frame is first matters: of several cameras, one without footage at the time asked
/// for goes on to its next recording, and if its picture came first the clock started there
/// and took the others along. So a frame well past the start waits a little for the others
/// (see `may_start`).
///
/// A time that none of the tiles has footage for is skipped (see `skip_gap`): on cameras
/// that record events only, one clip follows the other.
pub struct PlayClock {
    speed: u32,
    run: Mutex<Run>,
    /// The tiles playing by this clock.
    tiles: Mutex<Vec<std::sync::Weak<Tile>>>,
}

/// One uninterrupted stretch of a [`PlayClock`].
struct Run {
    /// Where it was asked to start, in ms, and when.
    from_ms: i64,
    created: Instant,
    /// (wall time, position in ms) the clock counts from, once started.
    anchor: Option<(Instant, i64)>,
}

impl PlayClock {
    /// A clock for playback from `from` (display seconds).
    pub fn new(speed: u32, from: i64) -> Arc<Self> {
        Arc::new(Self {
            speed: speed.max(1),
            run: Mutex::new(Run {
                from_ms: from * 1000,
                created: Instant::now(),
                anchor: None,
            }),
            tiles: Mutex::default(),
        })
    }

    /// `tile` plays by this clock from now on (until it stops).
    fn join(&self, tile: &Arc<Tile>) {
        lock(&self.tiles).push(Arc::downgrade(tile));
    }

    /// The tiles playing by this clock now.
    fn tiles(&self) -> Vec<Arc<Tile>> {
        let mut tiles = lock(&self.tiles);
        tiles.retain(|t| t.upgrade().is_some_and(|t| !t.stopped()));
        tiles.iter().filter_map(std::sync::Weak::upgrade).collect()
    }

    /// Whether a frame at `pos_ms` may be shown, and start the clock if it hasn't started.
    /// Not yet when it is well past where playback was to start and another tile may still
    /// have something nearer.
    fn may_start(&self, pos_ms: i64, now: Instant) -> bool {
        const NEAR_MS: i64 = 10_000;
        const WAIT: Duration = Duration::from_secs(5);
        {
            let run = lock(&self.run);
            if run.anchor.is_some()
                || pos_ms <= run.from_ms + NEAR_MS
                || now.saturating_duration_since(run.created) >= WAIT
            {
                return true;
            }
        }
        self.tiles().len() < 2
    }

    /// When to show a frame at `pos_ms` (starting the clock if it hasn't started).
    fn due(&self, pos_ms: i64, now: Instant) -> Instant {
        let (t0, p0) = *lock(&self.run).anchor.get_or_insert((now, pos_ms));
        let ahead = (pos_ms - p0) as f64 / f64::from(self.speed) / 1000.0;
        if ahead >= 0.0 {
            t0 + Duration::from_secs_f64(ahead)
        } else {
            t0.checked_sub(Duration::from_secs_f64(-ahead))
                .unwrap_or(t0)
        }
    }

    /// How far behind the clock a tile may fall before it starts again: 5 s of real
    /// time (more video at higher speeds).
    fn behind_limit_ms(&self) -> i64 {
        BEHIND_MS * i64::from(self.speed)
    }

    /// About how much video passes while a playback restarts (search, start, first key
    /// frame), so a restarting tile aims ahead of the clock rather than behind it.
    fn startup_lead_ms(&self) -> i64 {
        1_500 * i64::from(self.speed)
    }

    /// The clock's position at `now`, once started.
    fn position_ms(&self, now: Instant) -> Option<i64> {
        lock(&self.run).position_ms(self.speed, now)
    }

    /// The clock's position now, or where it is about to start.
    pub fn reached_ms(&self) -> i64 {
        let run = lock(&self.run);
        run.position_ms(self.speed, Instant::now())
            .unwrap_or(run.from_ms)
    }

    /// Go straight to the next footage when no tile has any for a while: the clock starts
    /// again there, with the first picture. Whether it did.
    fn skip_gap(&self, now: Instant) -> bool {
        let at = self.reached_ms();
        let mut next: Option<i64> = None;
        for t in self.tiles() {
            match t.next_picture(at) {
                Next::Soon => return false,
                Next::At(p) => next = Some(next.map_or(p, |n| n.min(p))),
                Next::Never => {}
            }
        }
        let Some(next) = next else { return false };
        let mut run = lock(&self.run);
        // Measured again: another tile may have skipped it just now.
        let at = run.position_ms(self.speed, now).unwrap_or(run.from_ms);
        if next - at <= GAP_MS * i64::from(self.speed) {
            return false;
        }
        log::debug!("playback: nothing for {} s, skipped", (next - at) / 1000);
        *run = Run {
            from_ms: next,
            created: now,
            anchor: None,
        };
        true
    }
}

impl Run {
    fn position_ms(&self, speed: u32, now: Instant) -> Option<i64> {
        let (t0, p0) = self.anchor?;
        let played = now.saturating_duration_since(t0).as_secs_f64() * f64::from(speed);
        Some(p0 + (played * 1000.0) as i64)
    }
}

/// A time without footage on any tile is skipped when it would take longer than this to
/// pass, in real time.
const GAP_MS: i64 = 1_500;

/// A tile whose next recording is further off than this (in real time) doesn't open it
/// until the clock is within [`OPEN_MS`] of it, when other tiles play meanwhile: the
/// recorder has few playback slots, and would send it all long before its time.
const HOLD_MS: i64 = 20_000;
const OPEN_MS: i64 = 5_000;

/// What to do with a decoded playback frame.
enum Turn {
    Show,
    /// The tile is too far behind the clock.
    Behind,
    Stopped,
}

/// Wait until the frame at `pos` is due.
fn wait_turn(tile: &Tile, c: &PlayClock, pos: i64) -> Turn {
    lock(&tile.ahead).frame = Some(pos);
    let turn = loop {
        if tile.stopped() {
            break Turn::Stopped;
        }
        let now = Instant::now();
        let mut wait = Duration::from_millis(50);
        if c.may_start(pos, now) {
            if let Some(n) = c.position_ms(now)
                && n - pos > c.behind_limit_ms()
            {
                log::debug!(
                    "playback {}: {} s behind, starting again at the clock",
                    tile.name,
                    (n - pos) / 1000
                );
                break Turn::Behind;
            }
            let left = c.due(pos, now).saturating_duration_since(now);
            if left.is_zero() {
                break Turn::Show;
            }
            wait = wait.min(left);
            if left <= Duration::from_millis(GAP_MS as u64) {
                std::thread::sleep(wait);
                continue;
            }
        }
        // A while to go: everyone's gap, or only this camera's.
        if c.skip_gap(now) {
            continue;
        }
        tile.set_gap(Some(Gap::Until(pos.div_euclid(1000))));
        std::thread::sleep(wait);
    };
    lock(&tile.ahead).frame = None;
    turn
}

/// Longest wait for the recorder to answer a playback search or start.
const REPLAY_REQUEST: Duration = Duration::from_secs(10);

/// A playback tile further behind the clock than this (in real time, see
/// `PlayClock::behind_limit_ms`) starts again near the clock's position (its recorder
/// can't deliver fast enough, e.g. several cameras at 4x).
const BEHIND_MS: i64 = 5_000;

/// Diagnostics for playback: how much video the recorder delivers per second of wall
/// time. Below the playback speed, playback has to freeze while it waits for more.
struct DeliveryRate {
    since: Instant,
    last_at: Option<Instant>,
    last_us: Option<u32>,
    media_us: i64,
    frames: u32,
    longest_gap: Duration,
}

impl DeliveryRate {
    const WINDOW: Duration = Duration::from_secs(5);

    fn new() -> Self {
        Self {
            since: Instant::now(),
            last_at: None,
            last_us: None,
            media_us: 0,
            frames: 0,
            longest_gap: Duration::ZERO,
        }
    }

    /// Record a frame; every few seconds returns a summary line for the log.
    fn frame(&mut self, us: u32, now: Instant) -> Option<String> {
        if let Some(l) = self.last_us {
            let d = i64::from(us.wrapping_sub(l));
            // A larger jump (a gap in the recording) isn't delivered video.
            if d <= 5_000_000 {
                self.media_us += d;
            }
        }
        if let Some(at) = self.last_at {
            self.longest_gap = self.longest_gap.max(now - at);
        }
        self.last_us = Some(us);
        self.last_at = Some(now);
        self.frames += 1;
        let wall = now - self.since;
        if wall < Self::WINDOW {
            return None;
        }
        let line = format!(
            "received {:.1} s of video in {:.1} s ({:.2}x), {} frames, longest gap {} ms",
            self.media_us as f64 / 1e6,
            wall.as_secs_f64(),
            self.media_us as f64 / 1e6 / wall.as_secs_f64(),
            self.frames,
            self.longest_gap.as_millis()
        );
        *self = Self {
            since: now,
            last_at: Some(now),
            last_us: Some(us),
            ..Self::new()
        };
        Some(line)
    }
}

fn decode_loop(
    tile: &Tile,
    rx: Receiver<Au>,
    hw: HwMode,
    repaint: &Repaint,
    clock: Option<Arc<PlayClock>>,
) {
    // Create the decoder up front (assuming H.264; swapped if the stream says otherwise):
    // opening a hardware device can take a second, which must not happen while frames queue.
    let mut dec: Option<Decoder> = match Decoder::new(Codec::H264, hw) {
        Ok(d) => Some(d),
        Err(e) => {
            log::warn!("tile {}: could not pre-create decoder: {e}", tile.id);
            None
        }
    };
    let mut seen_key = false;
    let mut errors = 0u32;
    let (mut fps_frames, mut fps_t0) = (0u32, Instant::now());
    let mut decode_busy = Duration::ZERO;
    // Playback position of frames not shown yet, by timestamp (see `Au::pos`); `HIDDEN` for
    // those that won't be (see `Au::hidden`).
    const HIDDEN: i64 = i64::MIN;
    let mut positions: HashMap<i64, i64> = HashMap::new();
    // Fell behind the clock: drop frames until a key frame near it (the reader starts
    // again there).
    let mut catching_up = false;
    while let Ok(au) = rx.recv() {
        // Playback audio, in turn after the frames before it were shown.
        if let Some(codec) = au.audio {
            if !catching_up && let Some(f) = &*lock(&tile.audio) {
                f.send(codec, au.data);
            }
            continue;
        }
        if catching_up {
            let now_ms = clock.as_ref().and_then(|c| c.position_ms(Instant::now()));
            let near = match (au.pos, now_ms) {
                (Some(p), Some(n)) => p >= n - 1_000,
                _ => true,
            };
            if !au.key || !near {
                continue;
            }
            catching_up = false;
        }
        if let (Some(pts), Some(pos)) = (au.pts_us, au.pos) {
            if positions.len() > 4096 {
                positions.clear(); // timestamps that never came out of the decoder
            }
            positions.insert(pts, if au.hidden { HIDDEN } else { pos });
        }
        if tile.stopped() {
            break;
        }
        let codec = au.codec.or_else(|| sniff_codec(&au.data));
        // (Re)create the decoder on the first key frame, or when the codec changes.
        // Nothing is decodable before the first key frame.
        if !seen_key && !au.key {
            continue;
        }
        seen_key = true;
        if dec
            .as_ref()
            .is_none_or(|d| codec.is_some_and(|c| c != d.codec()))
        {
            if !au.key {
                continue;
            }
            let codec = codec.unwrap_or(Codec::H264);
            match Decoder::new(codec, hw) {
                Ok(d) => dec = Some(d),
                Err(e) => {
                    tile.set_error(format!("decoder: {e}"));
                    continue;
                }
            }
        }
        let d = dec.as_mut().unwrap();
        lock(&tile.status).codec = Some(d.codec().name());
        let decode_began = Instant::now();
        let decoded = d.decode(&au.data, au.pts_us);
        decode_busy += decode_began.elapsed();
        match decoded {
            Ok(frames) => {
                errors = 0;
                for f in frames {
                    fps_frames += 1;
                    let el = fps_t0.elapsed();
                    let mut s = lock(&tile.status);
                    if el >= Duration::from_secs(1) {
                        s.fps = fps_frames as f32 / el.as_secs_f32();
                        s.decode_load = decode_busy.as_secs_f32() / el.as_secs_f32();
                        decode_busy = Duration::ZERO;
                        log::debug!("tile {} {}: {:.1} fps", tile.id, tile.name, s.fps);
                        (fps_frames, fps_t0) = (0, Instant::now());
                    }
                    s.res = Some((f.width, f.height));
                    s.backend = Some(if f.hw {
                        d.hw_backend().unwrap_or("hardware")
                    } else {
                        "software"
                    });
                    drop(s);
                    let pos = f.pts_us.and_then(|p| positions.remove(&p));
                    if pos == Some(HIDDEN) {
                        continue;
                    }
                    if let (Some(c), Some(pos)) = (&clock, pos) {
                        match wait_turn(tile, c, pos) {
                            Turn::Show => {}
                            Turn::Stopped => return,
                            Turn::Behind => {
                                tile.behind.store(true, Ordering::Relaxed);
                                catching_up = true;
                                break;
                            }
                        }
                    }
                    if let Some(pos) = pos {
                        let mut s = lock(&tile.status);
                        s.pos = Some(pos.div_euclid(1000));
                        s.gap = None;
                    }
                    let f = Arc::new(f);
                    tile.offer_tap(&f);
                    tile.offer_preroll(&f);
                    *lock(&tile.latest) = Some(f);
                    repaint();
                }
            }
            Err(e) => {
                errors += 1;
                log::debug!("tile {}: decode error: {e}", tile.id);
                if errors > 30 {
                    tile.set_error(format!("decoding keeps failing: {e}"));
                    dec = None; // start over at the next key frame
                    errors = 0;
                }
            }
        }
    }
}

fn file_loop(
    tile: &Tile,
    tx: &SyncSender<Au>,
    es: &PathBuf,
    index: &PathBuf,
    codec: Codec,
) -> Result<()> {
    let data = std::fs::read(es).with_context(|| format!("reading {}", es.display()))?;
    let text =
        std::fs::read_to_string(index).with_context(|| format!("reading {}", index.display()))?;
    // (is_key, timestamp µs, byte length) for each video frame, in stream order.
    let mut frames = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let v: serde_json::Value = serde_json::from_str(line).context("bad index line")?;
        let key = match v["kind"].as_str() {
            Some("I") => true,
            Some("P") => false,
            _ => continue,
        };
        let us = v["us"].as_u64().unwrap_or(0) as u32;
        let len = v["bytes"].as_u64().context("index line without bytes")? as usize;
        frames.push((key, us, len));
    }
    if frames.iter().map(|f| f.2).sum::<usize>() > data.len() {
        bail!("index does not match {}", es.display());
    }
    tile.set_state(format!(
        "replaying {}",
        es.file_name().unwrap_or_default().to_string_lossy()
    ));
    loop {
        let mut off = 0;
        let mut prev: Option<u32> = None;
        for &(key, us, len) in &frames {
            // Pace by the camera's own timestamps (µs, wrapping u32).
            let delta = prev.map_or(0, |p| us.wrapping_sub(p) as u64);
            let delta = if delta == 0 || delta > 1_000_000 {
                100_000
            } else {
                delta
            };
            if prev.is_some() {
                std::thread::sleep(Duration::from_micros(delta));
            }
            prev = Some(us);
            let au = Au {
                data: data[off..off + len].to_vec(),
                key,
                codec: Some(codec),
                pts_us: Some(us as i64),
                pos: None,
                hidden: false,
                audio: None,
            };
            off += len;
            if tile.stopped() || tx.send(au).is_err() {
                return Ok(());
            }
        }
    }
}

/// A view of the session's connection for `o.channel`, signing in first if there is no
/// working connection. Views share the connection: never sign one out.
pub(crate) async fn connect(o: &LiveOpts) -> Result<BcCamera> {
    if o.guard.rejected() {
        return Err(Rejected.into());
    }
    // After a failure, check the connection still works before handing it out again. The
    // check runs outside the lock, so other callers aren't held up while it waits.
    if o.guard.closed.load(Ordering::Relaxed) {
        return Err(SignedOut.into());
    }
    // (Others arriving meanwhile check too, rather than take a connection that may be
    // dead; the flag clears once a check passes.)
    if o.guard.suspect.load(Ordering::Relaxed) {
        let cam = o.guard.conn.lock().await.clone();
        let alive = match &cam {
            Some(c) if !c.is_closed() => answers(c).await,
            _ => false,
        };
        if alive {
            o.guard.suspect.store(false, Ordering::Relaxed);
        } else if let Some(cam) = cam {
            log::info!("the recorder connection stopped working; connecting again");
            let mut conn = o.guard.conn.lock().await;
            // Unless someone replaced it meanwhile.
            if conn.as_ref().is_some_and(|c| Arc::ptr_eq(c, &cam)) {
                *conn = None;
            }
            drop(conn);
            let _ = tokio::time::timeout(Duration::from_secs(2), cam.shutdown()).await;
        }
    }
    let mut conn = o.guard.conn.lock().await;
    if o.guard.rejected() {
        return Err(Rejected.into());
    }
    if o.guard.closed.load(Ordering::Relaxed) {
        return Err(SignedOut.into());
    }
    if let Some(cam) = conn.as_ref().filter(|c| !c.is_closed()) {
        return Ok(cam.for_channel(o.channel).await);
    }
    *conn = None;
    let cam = sign_in(o)
        .await
        .inspect_err(crate::open_files::note_if_exhausted)?;
    // A new sign-in reads the clock again (it may have changed, e.g. for DST), keeping
    // the last known one if that fails.
    if let Ok(Some(off)) = read_offset(&cam).await {
        o.guard.offset.store(off, Ordering::Relaxed);
    }
    // Signed out meanwhile (sign-out doesn't wait for a sign-in): don't keep it.
    if o.guard.closed.load(Ordering::Relaxed) {
        close(&cam).await;
        return Err(SignedOut.into());
    }
    let view = cam.for_channel(o.channel).await;
    *conn = Some(Arc::new(cam));
    Ok(view)
}

/// Whether the connection still works: any reply within 8 s (a busy recorder can be
/// slow), even an error one, shows it does; no reply, or an error saying the socket is
/// gone, shows it doesn't.
async fn answers(cam: &BcCamera) -> bool {
    match tokio::time::timeout(Duration::from_secs(8), cam.version()).await {
        Err(_) => false,
        Ok(Ok(_)) => true,
        Ok(Err(e)) => !transport_gone(&e),
    }
}

/// Errors that mean the connection itself is gone, not that the device refused something.
fn transport_gone(e: &bc::Error) -> bool {
    use bc::Error as E;
    matches!(
        e,
        E::Io(_)
            | E::DroppedConnection
            | E::DroppedConnectionTry(_)
            | E::BroadcastDroppedConnectionTry(_)
            | E::ConnectionShutdown
            | E::TokioBcSendError
            | E::TimeoutDisconnected
            | E::ConnectionUnavailable
            | E::DroppedSubscriber
            | E::JoinError(_)
    )
}

/// The recorder's UTC offset in seconds: as the session knows it, else read from `cam`
/// and kept for everyone. `None` when the device doesn't say.
pub(crate) async fn device_offset(guard: &LoginGuard, cam: &BcCamera) -> Result<Option<i64>> {
    if let Some(o) = guard.offset() {
        return Ok(Some(o));
    }
    let o = read_offset(cam).await?;
    if let Some(o) = o {
        guard.offset.store(o, Ordering::Relaxed);
    }
    Ok(o)
}

/// The device's clock was set, or may have been: read its offset again. Until that works
/// nobody gets the old one; the next to need it reads it (see [`device_offset`]).
pub(crate) async fn clock_was_set(guard: &LoginGuard, cam: &BcCamera) {
    guard.clock_set.store(true, Ordering::Relaxed);
    // Without one, playback took the device to be at UTC.
    let before = guard.offset.swap(i64::MIN, Ordering::Relaxed);
    let before = Some(before).filter(|o| *o != i64::MIN);
    // A few times: what runs all along, like the alerts, goes by what is found here.
    for wait in [0, 2, 5] {
        tokio::time::sleep(Duration::from_secs(wait)).await;
        match read_offset(cam).await {
            Ok(Some(o)) => guard.offset.store(o, Ordering::Relaxed),
            Ok(None) => {}
            Err(e) => {
                log::info!("the device's clock after setting it: {e:#}");
                continue;
            }
        }
        break;
    }
    if guard.offset() != before {
        guard.offset_moved.store(true, Ordering::Relaxed);
    }
}

/// How far a device's local time is ahead of the display time, in seconds: device time =
/// display time + shift. Learns the device's offset if it isn't known yet.
pub(crate) async fn shift(guard: &LoginGuard, cam: &BcCamera) -> Result<i64> {
    // A device without a clock setting works in UTC.
    let o = device_offset(guard, cam).await?.unwrap_or(0);
    crate::clock::adopt_display_offset(o);
    Ok(o - crate::clock::display_offset())
}

/// The device's UTC offset from its clock (at most 10 s; a busy recorder is slow).
///
/// Normally the zone it reports. Some cameras (an E1 Pro) report a zone their calendar
/// times don't use, so a shown clock that is clearly in another zone wins (see
/// `choose_offset`).
async fn read_offset(cam: &BcCamera) -> Result<Option<i64>> {
    let t = tokio::time::timeout(Duration::from_secs(10), cam.get_time())
        .await
        .context("the recorder didn't tell its time")??;
    let Some(t) = t else { return Ok(None) };
    let shown = crate::clock::days_from_civil(t.year(), u8::from(t.month()), t.day()) * 86_400
        + i64::from(t.hour()) * 3600
        + i64::from(t.minute()) * 60
        + i64::from(t.second());
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let reported = i64::from(t.offset().whole_seconds());
    let offset = choose_offset(shown, unix, reported);
    if offset != reported {
        log::info!(
            "device clock: reports UTC{reported:+} s but shows UTC{offset:+} s; using the shown time"
        );
    }
    Ok(Some(offset))
}

/// Most clock drift a device's shown time may have for it to count as a time zone.
pub(crate) const CLOCK_SLACK: i64 = 120;

/// The device's UTC offset: the `reported` zone, unless the `shown` wall-clock time sits
/// on another whole quarter hour from the real time `unix`, within `CLOCK_SLACK`. A
/// device clock that has merely drifted (10 minutes, say) keeps its reported zone instead
/// of being snapped to a wrong quarter hour.
pub(crate) fn choose_offset(shown: i64, unix: i64, reported: i64) -> i64 {
    match offset_from_clock(shown, unix) {
        Some(off) if off != reported && (shown - unix - off).abs() <= CLOCK_SLACK => off,
        _ => reported,
    }
}

/// The UTC offset a device's shown wall-clock time `shown` (as seconds of a calendar day
/// count) implies at Unix time `unix`, to the nearest quarter hour; `None` if it is beyond
/// any time zone (the device's clock is simply wrong).
pub(crate) fn offset_from_clock(shown: i64, unix: i64) -> Option<i64> {
    let q = 900;
    let off = (shown - unix + q / 2).div_euclid(q) * q;
    (-14 * 3600..=14 * 3600).contains(&off).then_some(off)
}

/// A new connection to the recorder, signed in.
async fn sign_in(o: &LiveOpts) -> Result<BcCamera> {
    let opts = BcCameraOpt {
        name: "recorder".to_owned(),
        channel_id: o.channel,
        addrs: vec![o.host],
        uid: None,
        port: Some(o.port),
        protocol: ConnectionProtocol::Tcp,
        discovery: DiscoveryMethods::None,
        max_discovery_retries: 1,
        credentials: Credentials {
            username: o.user.clone(),
            password: Some(o.password.as_str().to_owned()),
        },
        debug: false,
    };
    let cam = tokio::time::timeout(Duration::from_secs(15), BcCamera::new(&opts))
        .await
        .context("timed out connecting")?
        .context("could not connect")?;
    let login = tokio::time::timeout(Duration::from_secs(15), async {
        if o.guard.allows_weak() {
            cam.login().await
        } else {
            cam.login_require_aes().await
        }
    })
    .await
    .context("timed out logging in")?;
    login_outcome(&o.guard, login.map(|_| cam.encryption()))?;
    Ok(cam)
}

/// Record what a sign-in through `guard` ended with (`Ok`: the encryption agreed), and
/// turn bc's error into the app's markers (see `is_fatal`).
fn login_outcome(
    guard: &LoginGuard,
    login: std::result::Result<bc::bc_protocol::Encryption, bc::Error>,
) -> Result<()> {
    match login {
        Ok(e) => {
            guard.note_encryption(e);
            Ok(())
        }
        Err(e @ (bc::Error::AuthFailed | bc::Error::CameraLoginFail)) => {
            guard.rejected.store(true, Ordering::Relaxed);
            Err(anyhow::Error::new(e).context(Rejected))
        }
        Err(e @ bc::Error::WeakEncryption(_)) => {
            guard.refused_encryption.store(true, Ordering::Relaxed);
            Err(anyhow::Error::new(e).context(Unencrypted))
        }
        Err(e) => Err(anyhow::Error::new(e).context("sign-in did not complete")),
    }
}

/// A live tile: connect, stream, and on any failure try again with backoff until the
/// tile stops (or the failure is fatal). A stop ends it at once, even mid-wait.
async fn live_loop(tile: Arc<Tile>, opts: LiveOpts, new_decoder: NewDecoder) {
    let mut dec = new_decoder();
    let mut backoff = Duration::from_secs(1);
    let mut failures = 0;
    // When a stream last had a picture.
    let mut had_video: Option<Instant> = None;
    while !tile.stopped() {
        tile.set_state(connecting(failures + 1));
        // Dropping the attempt is safe: the stream stops itself in the background, and
        // the connection lock and half-made connections are released.
        let attempt = tokio::select! {
            biased;
            _ = tile.until_stopped() => return,
            r = run_live(&tile, &mut dec, &opts, &mut had_video) => r,
        };
        let mut decoder_gone = false;
        let wait = match attempt {
            Ok(Ended::Stopped) => return,
            Ok(Ended::DecoderGone) => {
                // The connection is fine: only the decoder needs starting again.
                log::warn!("tile {} {}: decoder gone; restarting", tile.id, tile.name);
                tile.set_error(DECODER_STOPPED);
                decoder_gone = true;
                backoff
            }
            Ok(Ended::StreamClosed { got_frames }) => {
                if got_frames {
                    backoff = Duration::from_secs(1);
                    failures = 0;
                }
                tile.set_error("stream ended");
                opts.guard.suspect();
                backoff
            }
            Err(e) if is_fatal(&e) => {
                tile.set_error(format!("{e}"));
                return;
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if empty_slot(&msg, had_video.map(|t| t.elapsed())) {
                    tile.set_state("no camera on this channel");
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                        _ = tile.until_stopped() => return,
                    }
                    continue;
                }
                tile.set_error(msg);
                opts.guard.suspect();
                backoff
            }
        };
        failures += 1;
        let retry = Retry {
            at: Some(Instant::now() + wait),
            attempt: failures + 1,
        };
        if !tile.wait_retry(retry).await {
            return;
        }
        if decoder_gone {
            dec = new_decoder();
        }
        backoff = next_backoff(backoff);
    }
}

/// State while waiting for a connection: logins take turns, so this can last a while.
fn connecting(attempt: u32) -> String {
    if attempt > 1 {
        format!("reconnecting (attempt {attempt})…")
    } else {
        "connecting…".to_owned()
    }
}

/// How long a camera that had a picture may refuse one before it counts as gone.
const SWITCHING: Duration = Duration::from_secs(60);

/// Whether the error `msg` means that no camera is connected: empty NVR slots answer 400 and
/// end the stream immediately. A camera that had a picture `ago` may do so too, while it
/// switches to another resolution or codec.
fn empty_slot(msg: &str, ago: Option<Duration>) -> bool {
    (msg.contains("400") || msg.contains("End of Stream")) && ago.is_none_or(|a| a >= SWITCHING)
}

enum Ended {
    Stopped,
    DecoderGone,
    StreamClosed { got_frames: bool },
}

async fn run_live(
    tile: &Tile,
    dec: &mut DecoderLink,
    o: &LiveOpts,
    had_video: &mut Option<Instant>,
) -> Result<Ended> {
    let cam = connect(o).await?;
    stream_live(&cam, tile, dec, o, had_video).await
}

async fn stream_live(
    cam: &BcCamera,
    tile: &Tile,
    dec: &mut DecoderLink,
    o: &LiveOpts,
    had_video: &mut Option<Instant>,
) -> Result<Ended> {
    tile.set_encryption(cam.encryption());
    tile.set_state("starting stream…");
    let mut stream = cam
        .start_video_with_handle(o.stream, o.handle, 0, false)
        .await
        .context("start stream")?;
    tile.set_state("live");
    let mut got_frames = false;
    let mut need_key = false;
    loop {
        if tile.stopped() {
            let _ = stream.shutdown().await;
            return Ok(Ended::Stopped);
        }
        // Watch the decoder too: with no frames to send it, a dead one would go unnoticed.
        let got = tokio::select! {
            biased;
            _ = &mut dec.exited => return Ok(Ended::DecoderGone),
            r = tokio::time::timeout(Duration::from_secs(10), stream.get_data()) => r,
        };
        let media = match got {
            Err(_) => bail!("no video for 10 s"),
            Ok(Err(e)) if got_frames => {
                log::info!("tile {}: {e}", tile.id);
                return Ok(Ended::StreamClosed { got_frames });
            }
            Ok(r) => r?.context("bad media packet")?,
        };
        tile.count(&media);
        let (data, key, vt, us) = match media {
            BcMedia::Iframe(f) => (f.data, true, f.video_type, f.microseconds),
            BcMedia::Pframe(f) => (f.data, false, f.video_type, f.microseconds),
            // Live sound plays as it arrives.
            BcMedia::Aac(a) => {
                tile.hear(AudioCodec::Aac, a.data);
                continue;
            }
            BcMedia::Adpcm(a) => {
                tile.hear(AudioCodec::Adpcm, a.data);
                continue;
            }
            _ => continue,
        };
        if need_key && !key {
            continue;
        }
        let codec = Some(match vt {
            VideoType::H264 => Codec::H264,
            VideoType::H265 => Codec::Hevc,
        });
        match dec.tx.try_send(Au {
            data,
            key,
            codec,
            pts_us: Some(us as i64),
            pos: None,
            hidden: false,
            audio: None,
        }) {
            Ok(()) => {
                need_key = false;
                got_frames = true;
                *had_video = Some(Instant::now());
            }
            // Decoder is behind: drop until the next key frame so it never sees a broken GOP.
            Err(TrySendError::Full(_)) => need_key = true,
            Err(TrySendError::Disconnected(_)) => return Ok(Ended::DecoderGone),
        }
    }
}

/// A playback tile. A stop ends it at once, even mid-wait (see `live_loop`).
async fn replay_loop(tile: Arc<Tile>, opts: ReplayOpts, new_decoder: NewDecoder) {
    opts.clock.join(&tile);
    play_recordings(&tile, &opts, new_decoder).await;
    // Nothing more comes from this one: the others needn't wait for it.
    lock(&tile.ahead).over = true;
}

async fn play_recordings(tile: &Arc<Tile>, opts: &ReplayOpts, new_decoder: NewDecoder) {
    // A busy recorder can refuse or drop a playback session; retry a few times, resuming
    // where the other tiles are by now so this one stays in step with the timeline.
    // After the last one, the tile waits for the user's Retry, then tries as many again.
    const ATTEMPTS: u32 = 5;
    let mut dec = new_decoder();
    let mut from = opts.from;
    // Only to begin with: what comes after the clip, or after an error, is the recorder's.
    let mut disk = opts.disk.clone();
    // Attempts so far, across rounds (shown on the tile), and within this round.
    let (mut total, mut attempt) = (0, 0);
    let mut backoff = Duration::from_secs(1);
    loop {
        total += 1;
        attempt += 1;
        let ended = tokio::select! {
            biased;
            _ = tile.until_stopped() => return,
            r = run_replay(tile, &mut dec, opts, from, disk.take()) => r,
        };
        match ended {
            Ok(ReplayEnd::Finished) if tile.stopped() => return,
            Ok(ReplayEnd::Finished) => {
                log::debug!("playback {}: no more recordings", tile.name);
                // Its last pictures first: the decoder ends when it has shown them.
                drop(dec);
                while !tile.decoder_done() {
                    if tile.stopped() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                tile.set_gap(Some(Gap::Over));
                return tile.set_state("no more recordings");
            }
            Ok(ReplayEnd::DecoderGone) => {
                // Not the recorder's doing: wait for the user (a decoder that keeps
                // failing would otherwise restart forever), then start a fresh round.
                log::warn!("playback {}: decoder gone", tile.name);
                tile.set_error(DECODER_STOPPED);
                let retry = Retry {
                    at: None,
                    attempt: total + 1,
                };
                if !tile.wait_retry(retry).await {
                    return;
                }
                dec = new_decoder();
                (attempt, backoff) = (0, Duration::from_secs(1));
            }
            Err(e) if is_fatal(&e) => return tile.set_error(format!("{e}")),
            Err(e) => {
                let msg = format!("{e:#}");
                if msg.contains("400") || msg.contains("End of Stream") {
                    return tile.set_state("no camera on this channel");
                }
                log::debug!("playback {}: {msg}; attempt {total} failed", tile.name);
                tile.set_error(msg);
                opts.live.guard.suspect();
                let retry = Retry {
                    at: (attempt < ATTEMPTS).then(|| Instant::now() + backoff),
                    attempt: total + 1,
                };
                // (Kept waiting for the user, its decoder has nothing to show either.)
                if retry.at.is_none() {
                    drop(dec);
                    lock(&tile.ahead).over = true;
                    if !tile.wait_retry(retry).await {
                        return;
                    }
                    lock(&tile.ahead).over = false;
                    dec = new_decoder();
                } else if !tile.wait_retry(retry).await {
                    return;
                }
                backoff = (backoff * 2).min(Duration::from_secs(8));
                if attempt >= ATTEMPTS {
                    (attempt, backoff) = (0, Duration::from_secs(1));
                }
            }
        }
        tile.set_state(connecting(total + 1));
        // Resume where the other tiles are by now, or at the start if nothing has played
        // yet: counting the time spent trying went past a short clip, on to the next one.
        from = opts.clock.reached_ms().div_euclid(1000);
    }
}

/// How a playback attempt ended, other than with an error.
enum ReplayEnd {
    /// No more recordings, or the tile stopped.
    Finished,
    /// The decode thread ended while the tile was still wanted.
    DecoderGone,
}

/// Most playback data held back for the decoder per tile. The recorder sends at about the
/// playback speed, in bursts of a few seconds, so this is a safety limit on memory, not
/// a working size (the debug log says when it is reached).
const BACKLOG_BYTES: usize = 32 << 20;

/// A playback tile's frames received but not yet taken by the decoder. The reader never
/// waits for the decoder (it shares the connection with every other stream), so bursts
/// from the recorder wait here; past [`BACKLOG_BYTES`] video skips to the next key frame.
#[derive(Default)]
struct Backlog {
    queue: std::collections::VecDeque<Au>,
    bytes: usize,
    /// Dropping video until a key frame (after skipping some).
    need_key: bool,
}

impl Backlog {
    fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Add `au`; false when it was dropped for lack of room.
    fn push(&mut self, au: Au) -> bool {
        let video = au.audio.is_none();
        if video && self.need_key && !au.key {
            return false;
        }
        if self.bytes + au.data.len() > BACKLOG_BYTES {
            if video {
                self.need_key = true;
            }
            return false;
        }
        if video {
            self.need_key = false;
        }
        self.bytes += au.data.len();
        self.queue.push_back(au);
        true
    }

    /// Hand the decoder what it has room for; false when it has gone.
    fn feed(&mut self, tx: &SyncSender<Au>) -> bool {
        while let Some(au) = self.queue.pop_front() {
            let n = au.data.len();
            match tx.try_send(au) {
                Ok(()) => self.bytes -= n,
                Err(TrySendError::Full(au)) => {
                    self.queue.push_front(au);
                    return true;
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
        true
    }
}

/// Playback audio: queued behind the video frames before it, so the decode thread passes
/// it on as their time comes. Only at 1× and only for the camera being heard.
fn replay_audio(tile: &Tile, backlog: &mut Backlog, speed: u32, codec: AudioCodec, data: Vec<u8>) {
    tile.has_audio.store(true, Ordering::Relaxed);
    if speed != 1 || !tile.audible() {
        return;
    }
    // In the backlog with the video, so it reaches the decode thread in order.
    backlog.push(Au {
        data,
        key: false,
        codec: None,
        pts_us: None,
        pos: None,
        hidden: false,
        audio: Some(codec),
    });
}

/// Wait for `work` and keep the decoder fed meanwhile: what is queued for it is still to be
/// shown (the end of a clip or recording, while the next one is set up).
async fn feeding<T>(backlog: &mut Backlog, dec: &DecoderLink, work: impl Future<Output = T>) -> T {
    let mut work = std::pin::pin!(work);
    loop {
        tokio::select! {
            biased;
            r = &mut work => return r,
            _ = tokio::time::sleep(Duration::from_millis(20)), if !backlog.is_empty() => {
                // (A decoder that has gone is noticed by what comes next.)
                backlog.feed(&dec.tx);
            }
        }
    }
}

/// Hand the decoder all that is queued for it; false when it has gone.
async fn drain(tile: &Tile, backlog: &mut Backlog, dec: &DecoderLink) -> bool {
    while !backlog.is_empty() && !tile.stopped() {
        if !backlog.feed(&dec.tx) {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    true
}

async fn run_replay(
    tile: &Tile,
    dec: &mut DecoderLink,
    o: &ReplayOpts,
    from: i64,
    disk: Option<Pick>,
) -> Result<ReplayEnd> {
    let mut backlog = Backlog::default();
    let mut after = None;
    if let Some(pick) = disk
        && let Some(clip) = pick.open(from).await
    {
        let alone = pick.no_recorder();
        match from_disk::play(tile, dec, o, from, clip, &mut backlog).await {
            from_disk::End::Over(_) if alone => {
                drain(tile, &mut backlog, dec).await;
                return Ok(ReplayEnd::Finished);
            }
            from_disk::End::Over(last) => after = last,
            from_disk::End::Stopped => return Ok(ReplayEnd::Finished),
            from_disk::End::DecoderGone => return Ok(ReplayEnd::DecoderGone),
        }
    }
    let t0 = Instant::now();
    let played = async {
        let cam = feeding(&mut backlog, dec, connect(&o.live)).await?;
        log::debug!(
            "playback {}: signed in after {} ms",
            tile.name,
            t0.elapsed().as_millis()
        );
        stream_replay(&cam, tile, dec, o, from, t0, &mut backlog, after).await
    }
    .await;
    if played.is_err() && after.is_some() {
        // The end of the clip is still shown before the error.
        drain(tile, &mut backlog, dec).await;
    }
    played
}

/// `after`: the clip on disk was played up to there (display ms); go on from it.
#[allow(clippy::too_many_arguments)]
async fn stream_replay(
    cam: &BcCamera,
    tile: &Tile,
    dec: &mut DecoderLink,
    o: &ReplayOpts,
    from: i64,
    t0: Instant,
    // Kept across recordings: the next one starts while the decoder is still showing the
    // end of this one.
    backlog: &mut Backlog,
    mut after: Option<i64>,
) -> Result<ReplayEnd> {
    use crate::clock::{self, Day, FrameClock, from_xml, to_xml};
    // Where a seek's time goes (`RUST_LOG=nvrlink::pipeline=debug`).
    let lap = |what: &str| {
        log::debug!(
            "playback {}: {what} after {} ms",
            tile.name,
            t0.elapsed().as_millis()
        );
    };
    tile.set_encryption(cam.encryption());
    if tile.stopped() {
        return Ok(ReplayEnd::Finished);
    }
    // Frames carry Unix times; the NVR's search and play messages use its local time.
    // Without it the search would ask for the wrong hours: fail and retry instead. (A
    // device that has no clock setting at all works in UTC.)
    let offset = device_offset(&o.live.guard, cam).await?.unwrap_or(0);
    // `from` and the positions handed on are display time; the device searches and plays
    // in its own.
    let shift = shift(&o.live.guard, cam).await?;
    let mut at = after.map_or(from, |ms| ms.div_euclid(1000)) + shift;
    // The clip on disk can go up to the end of its recording: no need to ask for that again.
    let mut slack = i64::from(after.is_some());
    let mut empty_days = 0;
    // The day's recordings, kept: catching up with the clock or moving to the next
    // recording needs no new search unless the list has nothing further.
    let mut listed: Option<(Day, Vec<bc::bc_protocol::Recording>)> = None;
    // Where the frames read so far end (display ms).
    let mut read_to: Option<i64> = after;
    while !tile.stopped() {
        let day = Day::from_local(at);
        let turn = feeding(backlog, dec, o.live.guard.replay_turn()).await;
        let known = listed.as_ref().is_some_and(|(d, recs)| {
            *d == day && recs.iter().any(|r| from_xml(&r.end) > at + slack)
        });
        if !known {
            tile.set_state("searching…");
            // Limited: a reply that never comes would hold the turn and stop every tile.
            let search = cam.search_recordings(
                o.live.stream,
                to_xml(day.start()),
                to_xml(day.start() + 86_399),
            );
            let search = tokio::time::timeout(REPLAY_REQUEST, search);
            let found = feeding(backlog, dec, search)
                .await
                .context("searching recordings timed out")?
                .context("searching recordings")?;
            lap("recordings found");
            listed = Some((day, found));
        }
        let recs = listed
            .as_ref()
            .map(|(_, r)| r.as_slice())
            .unwrap_or_default();
        if tile.stopped() {
            return Ok(ReplayEnd::Finished);
        }
        let Some(rec) = recs.iter().find(|r| from_xml(&r.end) > at + slack).cloned() else {
            // Nothing later today: try the next day once, then stop.
            empty_days += 1;
            if empty_days > 1 {
                return Ok(ReplayEnd::Finished);
            }
            at = day.add_days(1).start();
            continue;
        };
        empty_days = 0;
        slack = 0;
        let start = at.max(from_xml(&rec.start));
        let end = from_xml(&rec.end);
        let start_ms = (start - shift) * 1000;
        let speed = i64::from(o.speed.max(1));
        if start_ms - o.clock.reached_ms() > HOLD_MS * speed && o.clock.tiles().len() > 1 {
            // Others can set up theirs meanwhile.
            drop(turn);
            log::debug!(
                "playback {}: next recording at {}, waiting",
                tile.name,
                clock::hms(start)
            );
            tile.set_state("no footage at this time");
            while start_ms - o.clock.reached_ms() > OPEN_MS * speed {
                if tile.stopped() {
                    return Ok(ReplayEnd::Finished);
                }
                if !backlog.feed(&dec.tx)
                    || dec.exited.try_recv()
                        == Err(tokio::sync::oneshot::error::TryRecvError::Closed)
                {
                    lock(&tile.ahead).clip = None;
                    return Ok(ReplayEnd::DecoderGone);
                }
                if backlog.is_empty() {
                    lock(&tile.ahead).clip = Some((start_ms, read_to));
                    let at = o.clock.reached_ms();
                    if tile.next_picture(at) == Next::At(start_ms)
                        && !o.clock.skip_gap(Instant::now())
                    {
                        tile.set_gap(Some(Gap::Until(start - shift)));
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            lock(&tile.ahead).clip = None;
            at = start;
            continue;
        }
        // Until the first picture, the playhead shows where that will be. Later ones come
        // while the end of the last recording still plays.
        if read_to.is_none() {
            lock(&tile.status).pos = Some(start - shift);
        }
        tile.set_state("loading…");
        log::debug!(
            "playback {}: recording {}–{}, from {}",
            tile.name,
            clock::hms(from_xml(&rec.start)),
            clock::hms(end),
            clock::hms(start)
        );
        let begin = cam.start_replay(&rec, to_xml(start), o.speed, 0);
        let begin = tokio::time::timeout(REPLAY_REQUEST, begin);
        let mut stream = feeding(backlog, dec, begin)
            .await
            .context("starting playback timed out")?
            .context("starting playback")?;
        drop(turn);
        // "Behind" from frames of the stream before this one is out of date.
        tile.behind.store(false, Ordering::Relaxed);
        lap("playback started");
        if tile.stopped() {
            let _ = stream.shutdown().await;
            return Ok(ReplayEnd::Finished);
        }
        tile.set_state("waiting for video…");
        let mut got_video = false;
        let mut rate = DeliveryRate::new();
        let mut times = FrameClock::new(offset, (from_xml(&rec.start), end), start);
        // Set when this tile fell too far behind the shared clock: where to start again.
        let mut resync: Option<i64> = None;
        // Going over what came from the disk already: it starts at a key frame before the end
        // of that.
        let mut again = after.is_some_and(|ms| ms >= start_ms);
        loop {
            if tile.stopped() {
                let _ = stream.shutdown().await;
                return Ok(ReplayEnd::Finished);
            }
            if tile.behind.swap(false, Ordering::Relaxed)
                && let Some(ms) = o.clock.position_ms(Instant::now())
            {
                // What is queued is out of date now. Start a little ahead: by the time the
                // new stream's first frame arrives the clock has moved on.
                *backlog = Backlog::default();
                // (Not all of the clip from the disk was shown then.)
                after = None;
                resync = Some((ms + o.clock.startup_lead_ms()).div_euclid(1000) + shift);
                break;
            }
            if !backlog.feed(&dec.tx) {
                let _ = stream.shutdown().await;
                return Ok(ReplayEnd::DecoderGone);
            }
            // With frames waiting for the decoder, look back often to hand them over.
            let wait = if !backlog.is_empty() {
                Duration::from_millis(10)
            } else if read_to.is_some_and(|p| p + shift * 1000 >= end * 1000 - 1_500) {
                // At its end. Not every device says so; waiting for more would hold up the
                // next recording.
                Duration::from_secs(3)
            } else {
                Duration::from_secs(15)
            };
            // A dead decoder must not read as "the device stopped sending" (the end).
            let got = tokio::select! {
                biased;
                _ = &mut dec.exited => {
                    let _ = stream.shutdown().await;
                    return Ok(ReplayEnd::DecoderGone);
                }
                r = tokio::time::timeout(wait, stream.get_data()) => r,
            };
            let media = match got {
                Err(_) if !backlog.is_empty() => continue,
                Err(_) => break, // the device stopped sending: treat as the end
                Ok(Err(_)) => break,
                Ok(Ok(Err(e))) => {
                    log::debug!("tile {}: playback media error: {e}", tile.id);
                    continue;
                }
                Ok(Ok(Ok(m))) => m,
            };
            tile.count(&media);
            let (data, key, vt, us, time) = match media {
                BcMedia::Iframe(f) => (f.data, true, f.video_type, f.microseconds, f.time),
                BcMedia::Pframe(f) => (f.data, false, f.video_type, f.microseconds, None),
                // (Sound that came from the disk already isn't played again.)
                BcMedia::Aac(_) | BcMedia::Adpcm(_) if again => continue,
                BcMedia::Aac(a) => {
                    replay_audio(tile, backlog, o.speed, AudioCodec::Aac, a.data);
                    continue;
                }
                BcMedia::Adpcm(a) => {
                    replay_audio(tile, backlog, o.speed, AudioCodec::Adpcm, a.data);
                    continue;
                }
                _ => continue,
            };
            if let (true, Some(t)) = (key, time)
                && let Some(c) = times.key_frame(i64::from(t), us)
            {
                log::info!(
                    "playback {}: frame times are {c:+} s off their recording; corrected",
                    tile.name
                );
            }
            if let Some(line) = rate.frame(us, Instant::now()) {
                log::debug!("playback {} ({}x): {line}", tile.name, o.speed);
            }
            let pos = times.position_ms(us);
            if pos.is_some_and(|p| p > (end + 2) * 1000) {
                break;
            }
            let pos = pos.map(|p| p - shift * 1000);
            again = after.is_some_and(|ms| pos.is_some_and(|p| p <= ms));
            read_to = pos.max(read_to);
            let codec = Some(match vt {
                VideoType::H264 => Codec::H264,
                VideoType::H265 => Codec::Hevc,
            });
            let au = Au {
                data,
                key,
                codec,
                pts_us: Some(i64::from(us)),
                pos,
                hidden: again,
                audio: None,
            };
            if !got_video {
                got_video = true;
                lap(if key {
                    "first key frame"
                } else {
                    "first frame"
                });
                tile.set_state("playing");
            }
            if !backlog.push(au) {
                log::debug!(
                    "playback {}: decoder far behind, skipping to a key frame",
                    tile.name
                );
            }
        }
        let _ = stream.shutdown().await;
        // Continue with whatever comes after this recording, or where the clock is.
        at = resync.unwrap_or_else(|| end.max(at + 1));
    }
    // No more recordings: let the decoder show what is left (no stream is open now, so
    // waiting holds up nothing else).
    if !drain(tile, backlog, dec).await {
        return Ok(ReplayEnd::DecoderGone);
    }
    Ok(ReplayEnd::Finished)
}

/// Options for playing a test clip from disk: there is no device, and it is never looked for.
pub fn no_recorder() -> LiveOpts {
    let guard = LoginGuard::new(false);
    guard.rejected.store(true, Ordering::Relaxed);
    LiveOpts {
        host: std::net::Ipv4Addr::UNSPECIFIED.into(),
        port: 0,
        user: String::new(),
        password: Arc::default(),
        channel: 0,
        stream: StreamKind::Main,
        handle: None,
        guard,
    }
}

/// Options of a session already signed in over `cam` (a scripted connection).
#[cfg(test)]
pub(crate) async fn signed_in_over(cam: BcCamera) -> LiveOpts {
    let guard = LoginGuard::new(false);
    *guard.conn.lock().await = Some(Arc::new(cam));
    LiveOpts {
        // TEST-NET-1: nothing answers here.
        host: "192.0.2.1".parse().unwrap(),
        port: 9,
        user: "admin".into(),
        password: Arc::new("not-a-real-password".into()),
        channel: 0,
        stream: StreamKind::Sub,
        handle: None,
        guard,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_camera_that_switches_its_stream_is_not_an_empty_slot() {
        let refused = "start stream: code 400";
        assert!(empty_slot(refused, None));
        assert!(!empty_slot(refused, Some(Duration::from_secs(5))));
        assert!(empty_slot(refused, Some(SWITCHING)), "unplugged");
        assert!(!empty_slot("timed out connecting", None));
    }

    #[test]
    fn the_clock_starts_with_the_first_frame_and_runs_at_its_speed() {
        let t0 = Instant::now();
        let c = PlayClock::new(4, 10);
        assert_eq!(c.position_ms(t0), None, "not started");
        // The first frame anywhere starts it.
        assert_eq!(c.due(10_000, t0), t0);
        // Another tile's frame 2 s later in the recording is due 0.5 s later at 4x.
        assert_eq!(c.due(12_000, t0), t0 + Duration::from_millis(500));
        // A late frame is due already: shown at once, the clock doesn't move.
        let later = t0 + Duration::from_secs(1);
        assert!(c.due(11_000, later) < later);
        assert_eq!(c.position_ms(later), Some(14_000));
    }

    #[test]
    fn a_camera_that_skipped_ahead_does_not_start_the_clock_for_the_others() {
        let c = PlayClock::new(1, 1_000);
        let t0 = lock(&c.run).created;
        let (near, far) = (1_004_000, 1_480_000);
        // Alone, whatever comes is what there is to show.
        let tiles = [1, 2].map(|n| Tile::new(n, "test".into()));
        c.join(&tiles[0]);
        assert!(c.may_start(far, t0));
        // With another camera, it waits for that one's picture…
        c.join(&tiles[1]);
        assert!(!c.may_start(far, t0));
        assert!(c.may_start(near, t0));
        // …but not for good.
        assert!(c.may_start(far, t0 + Duration::from_secs(5)));
        // Once the clock runs, `due` keeps it in step.
        c.due(near, t0);
        assert!(c.may_start(far, t0));
    }

    /// A clock at 1× from `from` s with two tiles on it.
    fn shared_clock(from: i64) -> (Arc<PlayClock>, [Arc<Tile>; 2]) {
        let c = PlayClock::new(1, from);
        let tiles = [1, 2].map(|n| Tile::new(n, "test".into()));
        tiles.iter().for_each(|t| c.join(t));
        (c, tiles)
    }

    #[test]
    fn a_gap_is_skipped_only_when_no_tile_has_footage() {
        let (c, [a, b]) = shared_clock(1_000);
        let t0 = Instant::now();
        c.due(1_000_000, t0);
        // `a` waits with its next clip; `b` may show something any moment.
        lock(&a.ahead).frame = Some(1_480_000);
        assert!(!c.skip_gap(t0));
        // `b` plays: its next frame is due now.
        lock(&b.ahead).frame = Some(1_000_066);
        assert!(!c.skip_gap(t0));
        // `b` waits too, for an earlier clip: that is next.
        lock(&b.ahead).frame = Some(1_300_000);
        assert!(c.skip_gap(t0));
        assert_eq!(c.reached_ms(), 1_300_000);
        assert!(!c.skip_gap(t0), "once");
        // The clock starts again with that clip's first picture, whenever it comes.
        let later = t0 + Duration::from_secs(2);
        assert!(c.may_start(1_300_000, later));
        assert_eq!(c.due(1_300_000, later), later);
        // `b` has nothing left, its decoder has finished: `a` is next.
        *lock(&b.ahead) = Ahead {
            over: true,
            ..Default::default()
        };
        assert!(c.skip_gap(later));
        assert_eq!(c.reached_ms(), 1_480_000);
        // A tile that has been stopped doesn't count.
        let (c, [a, b]) = shared_clock(1_000);
        lock(&a.ahead).frame = Some(1_480_000);
        assert!(!c.skip_gap(t0));
        b.stop();
        assert!(c.skip_gap(t0));
    }

    #[test]
    fn a_held_recording_counts_once_what_came_before_was_shown() {
        let tile = Tile::new(1, "test".into());
        lock(&tile.ahead).clip = Some((500_000, None));
        assert_eq!(tile.next_picture(0), Next::At(500_000), "nothing before it");
        lock(&tile.ahead).clip = Some((500_000, Some(100_000)));
        assert_eq!(tile.next_picture(98_000), Next::Soon);
        lock(&tile.status).pos = Some(99);
        assert_eq!(tile.next_picture(98_000), Next::At(500_000), "shown");
        lock(&tile.status).pos = None;
        assert_eq!(tile.next_picture(106_000), Next::At(500_000), "never came");
    }

    #[test]
    fn a_frame_after_a_gap_is_shown_at_once_when_alone_and_waits_when_not() {
        // Alone: the next clip follows straight on.
        let c = PlayClock::new(1, 1_000);
        let tile = Tile::new(1, "test".into());
        c.join(&tile);
        c.due(1_000_000, Instant::now());
        let t0 = Instant::now();
        assert!(matches!(wait_turn(&tile, &c, 1_480_000), Turn::Show));
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert_eq!(tile.status().gap, None);

        // With another camera playing: it waits, and says for what.
        let (c, [a, _b]) = shared_clock(1_000);
        c.due(1_000_000, Instant::now());
        let waiting = {
            let (c, a) = (c.clone(), a.clone());
            std::thread::spawn(move || matches!(wait_turn(&a, &c, 1_480_000), Turn::Stopped))
        };
        let t0 = Instant::now();
        while a.status().gap.is_none() && t0.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(a.status().gap, Some(Gap::Until(1_480)));
        a.stop();
        assert!(waiting.join().unwrap());
    }

    #[tokio::test]
    async fn a_recording_far_ahead_is_not_opened_while_another_camera_plays() {
        let midnight = 1_000 * 86_400;
        let clip = (midnight + 50_000, midnight + 50_020);
        let rec = recorder_with_a_recording(clip, clip.0).await;
        let shift = crate::clock::display_offset();
        let from = clip.0 - 600 + shift;
        let clock = PlayClock::new(1, from);
        // Another camera is playing.
        let other = Tile::new(2, "other".into());
        clock.join(&other);
        clock.due(from * 1000, Instant::now());
        let tile = Tile::new(1, "test".into());
        let (decoder, given) = noting_decoder(&tile);
        let o = ReplayOpts {
            live: opts(rec.guard.clone()),
            from,
            speed: 1,
            clock: clock.clone(),
            disk: None,
        };
        let task = tokio::spawn(replay_loop(tile.clone(), o, decoder));
        let until = Some(Gap::Until(clip.0 + shift));
        assert!(eventually(Duration::from_secs(5), || tile.status().gap == until).await);
        assert!(rec.seeks.lock().unwrap().is_empty(), "opened too early");
        assert_eq!(tile.status().pos, None, "the playhead isn't there yet");
        // The other camera runs out of footage: now its clip is next, and is opened.
        other.stop();
        let got = || given.lock().unwrap().len() >= 2;
        assert!(eventually(Duration::from_secs(5), got).await);
        assert_eq!(*rec.seeks.lock().unwrap(), [clip.0]);
        tile.stop();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("stops")
            .unwrap();
    }

    fn opts(guard: Arc<LoginGuard>) -> LiveOpts {
        LiveOpts {
            // TEST-NET-1: nothing answers here.
            host: "192.0.2.1".parse().unwrap(),
            port: 9,
            user: "admin".into(),
            password: Arc::new("not-a-real-password".into()),
            channel: 0,
            stream: StreamKind::Sub,
            handle: None,
            guard,
        }
    }

    #[tokio::test]
    async fn no_connection_after_a_rejection() {
        let guard = LoginGuard::new(false);
        guard.rejected.store(true, Ordering::Relaxed);
        let e = tokio::time::timeout(Duration::from_secs(1), connect(&opts(guard)))
            .await
            .expect("must not try the network")
            .err()
            .expect("must fail");
        assert!(e.downcast_ref::<Rejected>().is_some());
        assert!(is_fatal(&e));
    }

    fn au(len: usize, key: bool) -> Au {
        Au {
            data: vec![0; len],
            key,
            codec: None,
            pts_us: None,
            pos: None,
            hidden: false,
            audio: None,
        }
    }

    #[test]
    fn backlog_feeds_the_decoder_in_order_without_waiting() {
        let (tx, rx) = sync_channel(2);
        let mut b = Backlog::default();
        for (i, key) in [true, false, false, false].into_iter().enumerate() {
            assert!(b.push(au(10 + i, key)));
        }
        // Room for two: the rest stay in the backlog, and feeding never blocks.
        assert!(b.feed(&tx));
        assert_eq!(b.queue.len(), 2);
        assert_eq!(rx.try_recv().unwrap().data.len(), 10);
        assert_eq!(rx.try_recv().unwrap().data.len(), 11);
        assert!(b.feed(&tx));
        assert!(b.is_empty());
        assert_eq!(b.bytes, 0);
        assert_eq!(rx.try_recv().unwrap().data.len(), 12);
        drop(rx);
        assert!(b.push(au(1, true)));
        assert!(!b.feed(&tx), "the decoder has gone");
    }

    #[test]
    fn a_full_backlog_skips_to_the_next_key_frame() {
        let mut b = Backlog::default();
        assert!(b.push(au(BACKLOG_BYTES - 10, true)));
        // No room: dropped, and every P-frame after it until a key frame.
        assert!(!b.push(au(20, false)));
        assert!(!b.push(au(1, false)));
        // Sound isn't held to key frames: it goes in while there is room.
        let mut sound = au(5, false);
        sound.audio = Some(AudioCodec::Aac);
        assert!(b.push(sound));
        b.queue.clear();
        b.bytes = 0;
        assert!(!b.push(au(1, false)), "still waiting for a key frame");
        assert!(b.push(au(1, true)));
        assert!(b.push(au(1, false)));
    }

    /// Every retry opens a socket: one left behind each time ends in "too many open
    /// files" (#26).
    #[tokio::test]
    async fn a_failed_sign_in_closes_its_socket() {
        use tokio::io::AsyncReadExt;
        let device = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = device.local_addr().unwrap();
        for hangs_up in [false, true] {
            let mut o = opts(LoginGuard::new(false));
            (o.host, o.port) = (addr.ip(), addr.port());
            let attempt = tokio::spawn(async move {
                // A device that says nothing: give up, as the app does.
                let _ = tokio::time::timeout(Duration::from_millis(300), connect(&o)).await;
            });
            let (mut socket, _) = device.accept().await.unwrap();
            if hangs_up {
                use tokio::io::AsyncWriteExt;
                socket.shutdown().await.unwrap();
            }
            // Reads the sign-in, then the end: the app closed its side.
            let mut sent = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), socket.read_to_end(&mut sent))
                .await
                .expect("the socket was left open")
                .ok();
            attempt.await.unwrap();
        }
    }

    #[tokio::test]
    async fn nothing_connects_after_signing_out() {
        let guard = LoginGuard::new(false);
        guard.disconnect().await;
        let e = tokio::time::timeout(Duration::from_secs(1), connect(&opts(guard)))
            .await
            .expect("must not try the network")
            .err()
            .expect("must fail");
        assert!(e.downcast_ref::<SignedOut>().is_some());
        // Pipelines stop instead of retrying.
        assert!(is_fatal(&e));
    }

    #[tokio::test]
    async fn signing_out_does_not_wait_long_for_a_busy_connection() {
        let guard = LoginGuard::new(false);
        // A sign-in under way holds the connection.
        let held = guard.conn.lock().await;
        tokio::time::timeout(
            Duration::from_secs(1),
            guard.disconnect_within(Duration::from_millis(50)),
        )
        .await
        .expect("gives up waiting");
        assert!(
            guard.closed.load(Ordering::Relaxed),
            "nothing connects again"
        );
        drop(held);
    }

    #[tokio::test]
    async fn live_tile_gives_up_after_a_rejection() {
        let guard = LoginGuard::new(false);
        guard.rejected.store(true, Ordering::Relaxed);
        let tile = Tile::new(1, "test".into());
        // Returns at once instead of retrying with backoff.
        tokio::time::timeout(
            Duration::from_secs(1),
            live_loop(tile.clone(), opts(guard), draining_decoder(&tile)),
        )
        .await
        .expect("live_loop must stop after a rejection");
        assert!(tile.status().error.unwrap().contains("rejected"));
    }

    #[test]
    fn a_new_tap_ignores_a_frame_left_by_an_earlier_one() {
        let f = Arc::new(Frame {
            width: 2,
            height: 2,
            y: vec![0; 4],
            uv: vec![128; 2],
            color: video::ColorSpace::Bt709,
            full_range: false,
            pts_us: None,
            hw: false,
        });
        let tile = Tile::new(1, "test".into());
        let first = tile.tap();
        tile.offer_tap(&f);
        assert_eq!(first.latest().unwrap().0, 1);
        drop(first);
        // The decoder checked `tap_wanted` before the drop and stored after the clear.
        *lock(&tile.tap) = Some((tile.tap_seq.fetch_add(1, Ordering::AcqRel) + 1, f.clone()));
        let second = tile.tap();
        assert!(second.latest().is_none(), "stale frame is not frame 0");
        tile.offer_tap(&f);
        assert_eq!(second.latest().unwrap().0, 3);
        drop(second);
        tile.offer_tap(&f);
        assert!(lock(&tile.tap).is_none(), "nothing stored with no tap");
    }

    fn sized(w: u32, h: u32) -> Arc<Frame> {
        Arc::new(Frame {
            width: w,
            height: h,
            y: vec![0; (w * h) as usize],
            uv: vec![128; (w * h / 2) as usize],
            color: video::ColorSpace::Bt709,
            full_range: false,
            pts_us: None,
            hw: false,
        })
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn preroll_keeps_frames_half_a_second_apart_and_three_at_most() {
        let t0 = Instant::now();
        let mut ring = PreRoll::default();
        let frames: Vec<_> = (0..12).map(|_| sized(4, 4)).collect();
        // 200 ms apart: those at 0, 600, 1200 and 1800 ms are kept, the first then dropped.
        for (i, f) in frames.iter().enumerate() {
            ring.offer(t0 + ms(i as u64 * 200), f);
        }
        let kept = ring.frames();
        assert_eq!(kept.len(), PREROLL_FRAMES);
        let times: Vec<_> = kept.iter().map(|(t, _)| (*t - t0).as_millis()).collect();
        assert_eq!(times, [600, 1200, 1800], "oldest dropped, spacing >= 0.5 s");
        assert!(Arc::ptr_eq(&kept[2].1, &frames[9]));
    }

    #[test]
    fn preroll_byte_cap_keeps_one_4k_frame() {
        let t0 = Instant::now();
        let mut ring = PreRoll::default();
        for i in 0..3 {
            ring.offer(t0 + ms(i * 600), &sized(3840, 2160));
        }
        assert_eq!(ring.frames().len(), 1, "two 4K frames exceed 24 MB");
        let mut hd = PreRoll::default();
        for i in 0..3 {
            hd.offer(t0 + ms(i * 600), &sized(1920, 1080));
        }
        assert_eq!(hd.frames().len(), 3, "three 1080p frames are 9 MB");
    }

    #[test]
    fn turning_the_preroll_off_clears_it() {
        let tile = Tile::new(1, "test".into());
        let f = sized(4, 4);
        tile.offer_preroll(&f);
        assert!(tile.preroll().is_empty(), "off: nothing kept");
        tile.set_preroll(true);
        tile.offer_preroll(&f);
        assert_eq!(tile.preroll().len(), 1);
        tile.set_preroll(false);
        assert!(tile.preroll().is_empty());
        tile.offer_preroll(&f);
        assert!(tile.preroll().is_empty());
    }

    /// Decode threads that take frames and do nothing with them.
    fn draining_decoder(tile: &Arc<Tile>) -> NewDecoder {
        let tile = tile.clone();
        Box::new(move || start_decoder(&tile, 8, |_, rx| while rx.recv().is_ok() {}))
    }

    /// A session already signed in over a scripted connection that accepts `msgs` (in
    /// order) and never answers any of them: a device that never sends video.
    async fn silent_session(msgs: &[u32]) -> Arc<LoginGuard> {
        use bc::bc_protocol::connection::mock::MockConnection;
        let mut script = MockConnection::new();
        for &m in msgs {
            script = script.expect_msg(m).reply_none();
        }
        let cam = BcCamera::from_mock_connection(script.build().await).await;
        cam.test_set_ability("preview", true).await;
        let guard = LoginGuard::new(false);
        *guard.conn.lock().await = Some(Arc::new(cam));
        guard
    }

    /// Poll `cond` every 5 ms for up to `limit`.
    async fn eventually(limit: Duration, cond: impl Fn() -> bool) -> bool {
        let end = Instant::now() + limit;
        while !cond() {
            if Instant::now() >= end {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        true
    }

    #[tokio::test]
    async fn a_stopped_live_tile_ends_within_a_second_while_no_video_comes() {
        use bc::bc::model::{MSG_ID_VIDEO, MSG_ID_VIDEO_STOP};
        let guard = silent_session(&[MSG_ID_VIDEO, MSG_ID_VIDEO_STOP]).await;
        let tile = Tile::new(1, "test".into());
        let task = tokio::spawn(live_loop(
            tile.clone(),
            opts(guard),
            draining_decoder(&tile),
        ));
        // Streaming, waiting on a device that sends nothing (it would wait 10 s).
        assert!(eventually(Duration::from_secs(2), || tile.status().state == "live").await);
        tile.stop();
        let t0 = Instant::now();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("the pipeline must end within 1 s of the stop")
            .unwrap();
        // Its decode thread follows (the queue into it closed).
        assert!(
            eventually(Duration::from_secs(1).saturating_sub(t0.elapsed()), || tile
                .decoder_done())
            .await
        );
    }

    #[tokio::test]
    async fn a_stopped_playback_tile_ends_while_another_signs_in() {
        let guard = LoginGuard::new(false);
        // Someone else is signing in (that can take 40 s), holding the connection.
        let signing_in = guard.conn.lock().await;
        let tile = Tile::new(1, "test".into());
        let o = ReplayOpts {
            live: opts(guard.clone()),
            from: 0,
            speed: 1,
            clock: PlayClock::new(1, 0),
            disk: None,
        };
        let task = tokio::spawn(replay_loop(tile.clone(), o, draining_decoder(&tile)));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!task.is_finished(), "waiting for the connection");
        tile.stop();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("the pipeline must end within 1 s of the stop")
            .unwrap();
        drop(signing_in);
    }

    /// A scripted recorder (see `recorder_with_a_day_long_recording`).
    struct Scripted {
        guard: Arc<LoginGuard>,
        /// The position each seek message asked for, in order.
        seeks: Arc<Mutex<Vec<i64>>>,
    }

    /// A signed-in recorder with one recording that covers the whole day starting at
    /// `midnight`. A playback set up on it sends a key frame taken at `began` and one
    /// more frame, then nothing.
    ///
    /// The script is strict about order: search, then seek, open, play, and the stop.
    async fn recorder_with_a_day_long_recording(midnight: i64, began: i64) -> Scripted {
        recorder_with_a_recording((midnight, midnight + 86_399), began).await
    }

    /// The same with a recording from `start` to `end` (device-local seconds).
    async fn recorder_with_a_recording((start, end): (i64, i64), began: i64) -> Scripted {
        use crate::clock::{from_xml, to_xml};
        use bc::bc::model::*;
        use bc::bc::xml::{BcXml, FileInfo, FileInfoList, xml_ver};
        use bc::bc_protocol::connection::mock::{MockConnection, reply_200_empty, reply_200_xml};
        use bc::bcmedia::model::{BcMediaIframe, BcMediaPframe};

        let files = |items: Vec<FileInfo>| BcXml {
            file_info_list: Some(FileInfoList {
                version: xml_ver(),
                items,
            }),
            ..Default::default()
        };
        let recording = FileInfo {
            name: Some("rec".into()),
            stream_type: Some("subStream".into()),
            start_time: Some(to_xml(start)),
            end_time: Some(to_xml(end)),
            ..Default::default()
        };
        // The search: a handle, the recording, nothing new, the end.
        let script = MockConnection::new()
            .expect_msg(MSG_ID_FILE_SEARCH_START)
            .reply_with(move |req| {
                let handle = FileInfo {
                    handle: Some(1),
                    ..Default::default()
                };
                reply_200_xml(req, files(vec![handle]))
            })
            .expect_msg(MSG_ID_FILE_SEARCH_NEXT)
            .reply_with(move |req| reply_200_xml(req, files(vec![recording])))
            .expect_msg(MSG_ID_FILE_SEARCH_NEXT)
            .reply_with(move |req| reply_200_xml(req, files(vec![])))
            .expect_msg(MSG_ID_FILE_SEARCH_END)
            .reply_with(reply_200_empty);
        let seeks = Arc::new(Mutex::new(Vec::new()));
        let script = {
            let seen = seeks.clone();
            script
                .expect_msg(MSG_ID_REPLAY_SEEK)
                .reply_with_xml(move |req, xml| {
                    if let Some(s) = &xml.replay_seek {
                        seen.lock().unwrap().push(from_xml(&s.seek_time));
                    }
                    reply_200_empty(req)
                })
                .expect_msg(MSG_ID_REPLAY_OPEN)
                .reply_with(reply_200_empty)
                .expect_msg(MSG_ID_REPLAY_START)
                .reply_with_many(move |req| {
                    let packet = |m: BcMedia| Bc {
                        meta: reply_200_empty(req).meta,
                        body: BcBody::ModernMsg(ModernMsg {
                            extension: None,
                            payload: Some(BcPayloads::Binary(
                                m.serialize(vec![]).expect("serializes"),
                            )),
                        }),
                    };
                    vec![
                        reply_200_empty(req),
                        packet(BcMedia::Iframe(BcMediaIframe {
                            video_type: VideoType::H264,
                            microseconds: 0,
                            time: Some(began as u32),
                            data: vec![1; 64],
                        })),
                        packet(BcMedia::Pframe(BcMediaPframe {
                            video_type: VideoType::H264,
                            microseconds: 66_000,
                            data: vec![2; 32],
                        })),
                    ]
                })
                .expect_msg(MSG_ID_REPLAY_STOP)
                .reply_with(reply_200_empty)
        };
        let cam = BcCamera::from_mock_connection(script.build().await).await;
        let guard = LoginGuard::new(false);
        // Its clock is known (UTC), so nothing asks for it.
        guard.offset.store(0, Ordering::Relaxed);
        *guard.conn.lock().await = Some(Arc::new(cam));
        Scripted { guard, seeks }
    }

    /// The video frames a tile's decoder was given: (key frame, position in ms).
    type Given = Arc<Mutex<Vec<(bool, Option<i64>)>>>;

    /// Decode threads that only note the video frames they are given.
    fn noting_decoder(tile: &Arc<Tile>) -> (NewDecoder, Given) {
        let given = Given::default();
        let (tile, out) = (tile.clone(), given.clone());
        let new: NewDecoder = Box::new(move || {
            let out = out.clone();
            start_decoder(&tile, 8, move |_, rx| {
                while let Ok(au) = rx.recv() {
                    if au.audio.is_none() {
                        out.lock().unwrap().push((au.key, au.pos));
                    }
                }
            })
        });
        (new, given)
    }

    /// Play the scripted recorder from `from` on a new tile until `frames` video frames
    /// have reached the decoder; they are returned, and the tile is stopped.
    async fn play_scripted(
        rec: &Scripted,
        from: i64,
        frames: usize,
    ) -> (Arc<Tile>, Vec<(bool, Option<i64>)>) {
        let tile = Tile::new(1, "test".into());
        let (decoder, given) = noting_decoder(&tile);
        let o = ReplayOpts {
            live: opts(rec.guard.clone()),
            from,
            speed: 1,
            clock: PlayClock::new(1, from),
            disk: None,
        };
        let task = tokio::spawn(replay_loop(tile.clone(), o, decoder));
        let arrived = eventually(Duration::from_secs(5), || {
            given.lock().unwrap().len() >= frames
        })
        .await;
        let s = tile.status();
        assert!(arrived, "no video: {} {:?}", s.state, s.error);
        tile.stop();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("stops")
            .unwrap();
        let given = given.lock().unwrap().clone();
        (tile, given)
    }

    #[tokio::test]
    async fn a_playback_asks_the_recorder_for_its_position_and_shows_what_comes() {
        let midnight = 1_000 * 86_400;
        let asked = midnight + 14 * 3600;
        // The recorder goes where asked: to the key frame 2 s before.
        let rec = recorder_with_a_day_long_recording(midnight, asked - 2).await;
        let (tile, given) = play_scripted(&rec, asked, 2).await;
        assert_eq!(*rec.seeks.lock().unwrap(), [asked], "one seek, to 14:00");
        // Both frames reached the decoder, placed by the key frame's own time.
        assert_eq!(
            given,
            [
                (true, Some((asked - 2) * 1000)),
                (false, Some((asked - 2) * 1000 + 66))
            ]
        );
        // The playhead shows the time asked for while the picture loads.
        assert_eq!(tile.status().pos, Some(asked));
    }

    /// A folder that is removed again.
    struct Folder(std::path::PathBuf);
    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A clip on disk, and what is given to the decoder: a picture every 500 ms from
    /// `first` to `last` (Unix s), then one more 30 ms after that.
    fn on_disk(name: &str, (first, last): (i64, i64), sample: bool) -> (Pick, Vec<i64>, Folder) {
        let dir = std::env::temp_dir().join(format!("nvrlink-disk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = crate::cache::Cache::open_at(Some(dir.clone()), 1 << 30).expect("opens");
        let key = crate::cache::ClipKey {
            camera: "192.0.2.1:9/0@0".into(),
            stream: StreamKind::Main,
        };
        let mut w = cache.writer(key.clone()).unwrap();
        let mut times: Vec<i64> = (first * 2..=last * 2).map(|half| half * 500).collect();
        times.push(last * 1000 + 30);
        for (i, ms) in times.iter().enumerate() {
            w.video(Codec::H264, i % 4 == 0, *ms, &[1; 32]).unwrap();
        }
        w.finish().unwrap();
        let shown = crate::clock::display_offset() * 1000;
        times.iter_mut().for_each(|t| *t += shown);
        let pick = Pick::of(cache, key, (first, last), sample);
        (pick, times, Folder(dir))
    }

    /// The video frames a decoder was given: (position in ms, not to be shown).
    type Shown = Arc<Mutex<Vec<(i64, bool)>>>;

    fn noting_what_is_shown(tile: &Arc<Tile>) -> (NewDecoder, Shown) {
        let given = Shown::default();
        let (tile, out) = (tile.clone(), given.clone());
        let new: NewDecoder = Box::new(move || {
            let out = out.clone();
            start_decoder(&tile, 8, move |_, rx| {
                while let Ok(au) = rx.recv() {
                    out.lock().unwrap().push((au.pos.unwrap(), au.hidden));
                }
            })
        });
        (new, given)
    }

    fn from_disk_opts(live: LiveOpts, from: i64, disk: Pick) -> ReplayOpts {
        ReplayOpts {
            live,
            from,
            speed: 1,
            clock: PlayClock::new(1, from),
            disk: Some(disk),
        }
    }

    #[tokio::test]
    async fn an_event_on_disk_plays_at_once_and_goes_on_from_the_recorder_where_it_ends() {
        let midnight = 1_000 * 86_400;
        let t = midnight + 14 * 3600;
        let zone = crate::clock::display_offset();
        // The recorder starts at a key frame that the clip has too.
        let rec = recorder_with_a_day_long_recording(midnight, t + 4).await;
        let (pick, on_disk, _folder) = on_disk("goes-on", (t, t + 4), false);
        let tile = Tile::new(1, "test".into());
        let (decoder, given) = noting_what_is_shown(&tile);
        // The recorder is busy with something else: the clip doesn't wait for it.
        let busy = rec.guard.replay_turn().await;
        let o = from_disk_opts(opts(rec.guard.clone()), t + 1 + zone, pick);
        let task = tokio::spawn(replay_loop(tile.clone(), o, decoder));
        let have = |n: usize| given.lock().unwrap().len() >= n;
        assert!(eventually(Duration::from_secs(5), || have(on_disk.len())).await);
        assert_eq!(tile.status().state, "playing");
        assert!(rec.seeks.lock().unwrap().is_empty());
        drop(busy);
        assert!(eventually(Duration::from_secs(5), || have(on_disk.len() + 2)).await);
        assert_eq!(*rec.seeks.lock().unwrap(), [t + 4], "from its last second");
        let mut all: Vec<_> = on_disk.iter().map(|ms| (*ms, false)).collect();
        // Seen already (the clip ends 30 ms later), then new.
        let again = (t + 4 + zone) * 1000;
        all.extend([(again, true), (again + 66, false)]);
        assert_eq!(*given.lock().unwrap(), all);
        assert!(!tile.status().from_disk);
        tile.stop();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn an_event_no_longer_on_disk_plays_from_the_recorder() {
        let midnight = 1_000 * 86_400;
        let t = midnight + 14 * 3600;
        let from = t + crate::clock::display_offset();
        let rec = recorder_with_a_day_long_recording(midnight, t).await;
        let (pick, _, _folder) = on_disk("gone", (t, t + 4), false);
        pick.delete();
        let tile = Tile::new(1, "test".into());
        let (decoder, given) = noting_what_is_shown(&tile);
        let o = from_disk_opts(opts(rec.guard.clone()), from, pick);
        let task = tokio::spawn(replay_loop(tile.clone(), o, decoder));
        assert!(eventually(Duration::from_secs(5), || given.lock().unwrap().len() >= 2).await);
        assert_eq!(*rec.seeks.lock().unwrap(), [t]);
        assert_eq!(given.lock().unwrap()[0], (from * 1000, false));
        tile.stop();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_clip_plays_to_its_end_when_the_recorder_cant_be_reached() {
        let t = 1_000 * 86_400;
        for sample in [false, true] {
            let (pick, on_disk, _folder) = on_disk(&format!("alone-{sample}"), (t, t + 4), sample);
            let tile = Tile::new(1, "test".into());
            let (decoder, given) = noting_what_is_shown(&tile);
            let from = t + crate::clock::display_offset();
            // (The password was rejected: nothing is sent.)
            let o = from_disk_opts(no_recorder(), from, pick);
            replay_loop(tile.clone(), o, decoder).await;
            let all: Vec<_> = on_disk.iter().map(|ms| (*ms, false)).collect();
            assert!(eventually(Duration::from_secs(2), || *given.lock().unwrap() == all).await);
            assert_eq!(tile.status().error.is_some(), !sample);
        }
    }

    #[tokio::test]
    async fn frames_stamped_in_local_time_show_the_recordings_time() {
        let midnight = 1_000 * 86_400;
        let clip = (midnight + 15 * 3600 + 480, midnight + 15 * 3600 + 504);
        // A camera behind a recorder at UTC-8 that stamps its frames in local time.
        let rec = recorder_with_a_recording(clip, clip.0).await;
        rec.guard.offset.store(-8 * 3600, Ordering::Relaxed);
        let shown = crate::clock::display_offset() + 8 * 3600;
        let (_, given) = play_scripted(&rec, clip.0 + shown, 2).await;
        assert_eq!(*rec.seeks.lock().unwrap(), [clip.0]);
        assert_eq!(
            given,
            [
                (true, Some((clip.0 + shown) * 1000)),
                (false, Some((clip.0 + shown) * 1000 + 66))
            ]
        );
    }

    #[tokio::test]
    async fn a_decoder_that_panics_shows_an_error_and_is_started_again() {
        use bc::bc::model::{MSG_ID_VIDEO, MSG_ID_VIDEO_STOP};
        let guard = silent_session(&[
            MSG_ID_VIDEO,
            MSG_ID_VIDEO_STOP,
            MSG_ID_VIDEO,
            MSG_ID_VIDEO_STOP,
        ])
        .await;
        let tile = Tile::new(1, "test".into());
        // The first decode thread panics once streaming starts; later ones work.
        let started = Arc::new(AtomicUsize::new(0));
        let new_decoder: NewDecoder = {
            let (tile, started) = (tile.clone(), started.clone());
            Box::new(move || {
                let first = started.fetch_add(1, Ordering::SeqCst) == 0;
                start_decoder(&tile, 8, move |t, rx| {
                    if first {
                        while t.status().state != "live" {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        panic!("test: decoder bug");
                    }
                    while rx.recv().is_ok() {}
                })
            })
        };
        let task = tokio::spawn(live_loop(tile.clone(), opts(guard), new_decoder));
        // Noticed without any frame to send: an error with a retry countdown, not a
        // frozen "live" tile.
        assert!(eventually(Duration::from_secs(2), || tile.status().retry.is_some()).await);
        let s = tile.status();
        assert_eq!(s.error.as_deref(), Some(DECODER_STOPPED));
        assert_eq!(s.retry.unwrap().attempt, 2);
        assert_eq!(started.load(Ordering::SeqCst), 1, "not before the wait");
        tile.retry_now();
        assert!(
            eventually(Duration::from_secs(2), || {
                let s = tile.status();
                s.state == "live" && s.error.is_none()
            })
            .await
        );
        assert_eq!(started.load(Ordering::SeqCst), 2, "a new decoder");
        tile.stop();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("stops")
            .unwrap();
    }

    #[test]
    fn live_backoff_doubles_up_to_fifteen_seconds() {
        let mut d = Duration::from_secs(1);
        let mut seen = vec![d.as_secs()];
        for _ in 0..6 {
            d = next_backoff(d);
            seen.push(d.as_secs());
        }
        assert_eq!(seen, [1, 2, 4, 8, 15, 15, 15]);
    }

    #[tokio::test]
    async fn retry_now_cuts_the_wait_short() {
        let tile = Tile::new(1, "test".into());
        let retry = Retry {
            at: Some(Instant::now() + Duration::from_secs(60)),
            attempt: 2,
        };
        let waiting = {
            let tile = tile.clone();
            tokio::spawn(async move { tile.wait_retry(retry).await })
        };
        while tile.status().retry.is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(tile.status().retry, Some(retry));
        tile.retry_now();
        let go = tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("Retry must end the wait")
            .unwrap();
        assert!(go);
        assert_eq!(tile.status().retry, None);
    }

    #[tokio::test]
    async fn retry_without_a_time_waits_for_the_user_or_a_stop() {
        let tile = Tile::new(1, "test".into());
        let retry = Retry {
            at: None,
            attempt: 6,
        };
        let waiting = {
            let tile = tile.clone();
            tokio::spawn(async move { tile.wait_retry(retry).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!waiting.is_finished(), "must wait for the user");
        tile.stop();
        let go = tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("a stop must end the wait")
            .unwrap();
        assert!(!go);
    }

    #[test]
    fn retry_now_does_nothing_when_not_waiting() {
        let tile = Tile::new(1, "test".into());
        tile.retry_now();
        // No stored permit: a later wait is not cut short by an old click.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let start = Instant::now();
        rt.block_on(tile.wait_retry(Retry {
            at: Some(Instant::now() + Duration::from_millis(300)),
            attempt: 2,
        }));
        assert!(start.elapsed() >= Duration::from_millis(300));
    }

    #[test]
    fn offsets_from_the_shown_clock() {
        let unix = 1_764_547_863; // 2026-12-01 00:11:03 UTC
        // Shows UTC (the E1 Pro case): 0, whatever zone it reports.
        assert_eq!(offset_from_clock(unix + 2, unix), Some(0));
        // Pacific, a few seconds slow.
        assert_eq!(
            offset_from_clock(unix - 8 * 3600 - 40, unix),
            Some(-8 * 3600)
        );
        // India (+5:30), a minute fast.
        assert_eq!(offset_from_clock(unix + 19_800 + 60, unix), Some(19_800));
        // A clock days off: no zone explains it.
        assert_eq!(offset_from_clock(unix + 3 * 86_400, unix), None);
    }

    #[test]
    fn the_reported_zone_wins_unless_the_clock_is_clearly_in_another() {
        let unix = 1_764_633_600;
        let pst = -8 * 3600;
        // Shows the zone it reports.
        assert_eq!(choose_offset(unix + pst + 20, unix, pst), pst);
        // Reports UTC-8 but its calendar is UTC (the E1 Pro case).
        assert_eq!(choose_offset(unix + 30, unix, pst), 0);
        // A clock 10 minutes fast is drift, not a zone: keep the reported one.
        assert_eq!(choose_offset(unix + pst + 600, unix, pst), pst);
        assert_eq!(choose_offset(unix + 600, unix, pst), pst);
        // A clock days off: the reported zone.
        assert_eq!(choose_offset(unix + 3 * 86_400, unix, pst), pst);
    }

    /// Setting a clock that was days off, in summer: the zone without daylight saving was
    /// all there was to go by before.
    #[tokio::test]
    async fn a_set_clock_replaces_the_offset_everyone_uses() {
        use bc::bc::model::MSG_ID_GET_GENERAL;
        use bc::bc::xml::{BcXml, SystemGeneral};
        use bc::bc_protocol::connection::mock::{MockConnection, reply_200_xml, reply_err_code};
        let shows = |offset: i64| {
            move |req: &bc::bc::model::Bc| {
                let t = crate::clock::to_xml(crate::clock::now_local(offset));
                let general = SystemGeneral {
                    time_zone: Some(-3600),
                    year: Some(t.year),
                    month: Some(t.month),
                    day: Some(t.day),
                    hour: Some(t.hour),
                    minute: Some(t.minute),
                    second: Some(t.second),
                    ..Default::default()
                };
                let system_general = Some(general);
                reply_200_xml(
                    req,
                    BcXml {
                        system_general,
                        ..Default::default()
                    },
                )
            }
        };
        let script = MockConnection::new()
            .expect_msg(MSG_ID_GET_GENERAL)
            .reply_with(shows(3600 - 3 * 86_400))
            // Busy right after: asked again.
            .expect_msg(MSG_ID_GET_GENERAL)
            .reply_with(|req| reply_err_code(req, 400))
            .expect_msg(MSG_ID_GET_GENERAL)
            .reply_with(shows(7200))
            .expect_msg(MSG_ID_GET_GENERAL)
            .reply_with(shows(7200));
        let cam = BcCamera::from_mock_connection(script.build().await).await;
        cam.test_set_ability("general", false).await;
        let guard = LoginGuard::new(false);
        assert_eq!(device_offset(&guard, &cam).await.unwrap(), Some(3600));
        clock_was_set(&guard, &cam).await;
        assert_eq!(guard.offset(), Some(7200));
        assert!(guard.take_offset_moved());
        assert!(guard.take_clock_set());
        assert!(!guard.take_offset_moved(), "told once");
        // The same offset as before: nothing is out of date.
        clock_was_set(&guard, &cam).await;
        assert_eq!(guard.offset(), Some(7200));
        assert!(!guard.take_offset_moved());
        assert!(guard.take_clock_set(), "but its clock was set");
    }

    #[test]
    fn fatal_errors() {
        let weak = anyhow::Error::new(bc::Error::WeakEncryption(
            bc::bc_protocol::Encryption::BcEncrypt,
        ))
        .context(Unencrypted);
        assert!(is_fatal(&weak));
        let other = anyhow::anyhow!("connection reset").context("sign-in did not complete");
        assert!(!is_fatal(&other));
    }

    #[test]
    fn remove_exception_revokes_a_running_sessions_downgrade() {
        let guard = LoginGuard::new(true);
        assert!(guard.allows_weak());
        guard.require_aes();
        assert!(
            !guard.allows_weak(),
            "later sign-ins call login_require_aes"
        );
        // That sign-in's refusal is marked, for the app to offer connecting without.
        let refused = login_outcome(
            &guard,
            Err(bc::Error::WeakEncryption(
                bc::bc_protocol::Encryption::BcEncrypt,
            )),
        )
        .unwrap_err();
        assert!(is_fatal(&refused));
        assert!(guard.refused_encryption());
        assert!(!guard.rejected());
        assert_eq!(guard.encryption(), None);
    }

    /// A clip made with the `ffmpeg` CLI, as the packets a camera would send.
    fn clip(encoder: &str, codec: Codec, size: &str) -> Option<Vec<Au>> {
        let kind = if codec == Codec::H264 { "h264" } else { "hevc" };
        let name = format!("nvrlink-switch-{}-{size}.{kind}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let made = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("testsrc=size={size}:rate=10"))
            .args(["-frames:v", "10", "-pix_fmt", "yuv420p", "-bf", "0"])
            .args(["-c:v", encoder, "-f", kind])
            .stderr(std::process::Stdio::null())
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            return None;
        }
        let mut input = video::ff::format::input(&path).unwrap();
        let aus = input
            .packets()
            .map(|(_, p)| Au {
                data: p.data().unwrap().to_vec(),
                key: p.is_key(),
                codec: Some(codec),
                pts_us: None,
                pos: None,
                hidden: false,
                audio: None,
            })
            .collect();
        let _ = std::fs::remove_file(&path);
        Some(aus)
    }

    #[test]
    fn pictures_seen_already_are_decoded_but_not_shown() {
        let Some(mut aus) = clip("libx264", Codec::H264, "320x240") else {
            if std::env::var_os("NVRLINK_REQUIRE_FFMPEG").is_some_and(|v| v == "1") {
                panic!("no ffmpeg CLI with libx264");
            }
            eprintln!("SKIPPED: no ffmpeg CLI with libx264");
            return;
        };
        let tile = Tile::new(1, "test".into());
        let clock = PlayClock::new(1, 1_000);
        clock.join(&tile);
        let (tx, rx) = sync_channel(1000);
        for (i, au) in aus.iter_mut().enumerate() {
            let ms = i as i64 * 20;
            au.pts_us = Some(ms * 1000);
            au.pos = Some(1_000_000 + ms);
            au.hidden = i < 6;
        }
        let total = aus.len();
        aus.into_iter().for_each(|a| tx.send(a).unwrap());
        drop(tx);
        let shown = Arc::new(AtomicUsize::new(0));
        let repaint: Repaint = {
            let shown = shown.clone();
            Arc::new(move || {
                shown.fetch_add(1, Ordering::SeqCst);
            })
        };
        decode_loop(&tile, rx, HwMode::Off, &repaint, Some(clock.clone()));
        assert_eq!(shown.load(Ordering::SeqCst), total - 6);
        assert_eq!(tile.status().error, None);
        assert!(
            clock.reached_ms() >= 1_000_120,
            "it starts with the first one shown"
        );
    }

    /// What a camera's new resolution or codec looks like from here, when its stream goes on.
    #[test]
    fn the_picture_goes_on_when_the_stream_changes_size_or_codec() {
        let clips = [
            ("libx264", Codec::H264, "640x360"),
            ("libx264", Codec::H264, "1280x720"),
            ("libx265", Codec::Hevc, "1280x720"),
            ("libx265", Codec::Hevc, "640x480"),
            ("libx264", Codec::H264, "640x360"),
        ];
        for hw in [HwMode::Off, HwMode::Auto] {
            let tile = Tile::new(1, "test".into());
            let (tx, rx) = std::sync::mpsc::sync_channel(1000);
            for (encoder, codec, size) in clips {
                let Some(aus) = clip(encoder, codec, size) else {
                    if std::env::var_os("NVRLINK_REQUIRE_FFMPEG").is_some_and(|v| v == "1") {
                        panic!("no ffmpeg CLI with {encoder}");
                    }
                    eprintln!("SKIPPED: no ffmpeg CLI with {encoder}");
                    return;
                };
                aus.into_iter().for_each(|a| tx.send(a).unwrap());
            }
            drop(tx);
            let seen = Arc::new(Mutex::new(Vec::new()));
            let repaint: Repaint = {
                let (tile, seen) = (tile.clone(), seen.clone());
                Arc::new(move || {
                    let f = lock(&tile.latest).clone().unwrap();
                    let codec = tile.status().codec.unwrap();
                    lock(&seen).push((codec, f.width, f.height));
                })
            };
            decode_loop(&tile, rx, hw, &repaint, None);
            let mut seen = lock(&seen).clone();
            assert_eq!(seen.len(), 50, "{hw:?}: no picture is lost");
            seen.dedup();
            let want = [
                ("H.264", 640, 360),
                ("H.264", 1280, 720),
                ("HEVC", 1280, 720),
                ("HEVC", 640, 480),
                ("H.264", 640, 360),
            ];
            assert_eq!(seen, want, "{hw:?}");
            assert_eq!(tile.status().error, None);
        }
    }
}
