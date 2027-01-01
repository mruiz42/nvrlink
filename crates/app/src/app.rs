//! The window: layout toolbar, camera sidebar and the live-view grid with drag-and-drop.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, CursorIcon, FontId, Id, LayerId, Order, Rect, Sense, Stroke, StrokeKind,
    pos2, vec2,
};
use eframe::egui_wgpu;
use video::HwMode;

use bc::bc_protocol::{Direction, Encryption, LensPart, StreamKind};

use crate::alerts::{self, AlertService, Alerts};
use crate::camera_settings::{self, CameraSettings};
use crate::creds;
use crate::fake;
use crate::groups;
use crate::labeler::{self, Burst, FrameSource, Labeler};
use crate::labels::Action as LabelAction;
use crate::layout::{Arrangement, ChannelKey, PRESETS, Pin, Preset, pick_stream};
use crate::login::{self, ConnectOpts, LoginEvent, LoginForm, Remembered, Session};
use crate::model::{self, ModelManager};
use crate::notify::Notifier;
use crate::pipeline::{self, LiveOpts, Repaint, ReplayOpts, Source, Tile, TileStatus};
use crate::playback::{self, Playback};
use crate::render::{VideoCallback, VideoRenderer};
use crate::settings::{ControlMode, Settings};
use crate::settings_ui;

/// Keep pipelines of cameras that left the screen running this long, so flipping pages
/// back and forth (or dragging a camera away and back) is instant.
const HIDDEN_GRACE: Duration = Duration::from_secs(10);
const ACCENT: Color32 = Color32::from_rgb(64, 156, 255);

/// A camera the app knows about.
pub struct Channel {
    pub key: ChannelKey,
    pub name: String,
    /// Camera model, once the device has told us (e.g. "RLC-810A").
    pub model: Option<String>,
    pub source: Source,
    /// Stable id: keys the GPU textures, so they survive moves between slots.
    pub id: u64,
}

/// How a `--file` clip's key starts.
pub const FILE_KEY_PREFIX: &str = "file:";

impl Channel {
    /// A `--file` clip listed as a file. A clip standing in for a fake device's camera
    /// (`NVRLINK_FAKE_DEVICES`) is keyed like a device's camera and counts as one.
    fn is_file(&self) -> bool {
        self.key.starts_with(FILE_KEY_PREFIX)
    }
}

/// Where a snapshot went, for the toolbar.
struct SnapshotNotice {
    /// Filled in by the saving thread: the file, or why it failed.
    result: Arc<std::sync::Mutex<Option<Result<PathBuf, String>>>>,
    shown_until: Instant,
}

/// The right panel's tabs in live mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RightTab {
    #[default]
    Alerts,
    Tune,
}

impl RightTab {
    /// From `--open-panel`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "alerts" => Some(Self::Alerts),
            "tune" => Some(Self::Tune),
            _ => None,
        }
    }
}

/// Thumbnail textures kept for the alert list.
const THUMBS_MAX: usize = 64;
/// Height of an alert row without and with a thumbnail.
const ALERT_ROW_H: f32 = 36.0;
const ALERT_ROW_PIC_H: f32 = 56.0;
/// Space left of an alert's thumbnail (after the kind's colour bar).
const THUMB_PAD: f32 = 6.0;

struct Running {
    tile: Arc<Tile>,
    hidden_since: Option<Instant>,
}

/// What the background name lookup finds: channel → (name, model), and the device's own
/// name.
type Names = (HashMap<u8, (String, Option<String>)>, Option<String>);
/// Where the background name lookup leaves its result.
type NamesInbox = Arc<std::sync::Mutex<Option<Names>>>;

/// A signed-in device (an NVR or a camera) and what runs for it.
struct Device {
    info: Remembered,
    guard: Arc<pipeline::LoginGuard>,
    /// "host:port/": how its cameras' keys start.
    prefix: String,
    alert_service: Option<AlertService>,
    names: Option<NamesInbox>,
}

/// A saved device signing in in the background (at start, or Reconnect).
struct Connecting {
    info: Remembered,
    rx: std::sync::mpsc::Receiver<login::SignInResult>,
}

/// A device's state, for its sidebar group.
#[derive(Clone)]
enum DeviceState {
    Connected,
    Connecting,
    /// Why it couldn't sign in.
    Offline(String),
    /// Remembered, not signed in.
    SignedOut,
}

/// Why a saved device couldn't sign in.
struct Offline {
    why: String,
    /// It refused encryption: signing in again needs the user's choice (the offer), as
    /// retrying would fail the same way.
    unencrypted: bool,
}

impl Offline {
    fn because(why: impl Into<String>) -> Self {
        Self {
            why: why.into(),
            unencrypted: false,
        }
    }

    fn wont_encrypt() -> Self {
        Self {
            why: login::WONT_ENCRYPT.to_owned(),
            unencrypted: true,
        }
    }
}

/// A device as listed in the sidebar.
struct SidebarDevice {
    info: Remembered,
    prefix: String,
    state: DeviceState,
}

/// What a click in the sidebar asks for (applied after it is drawn).
enum SideAction {
    /// Sign in with the saved password, or open the sign-in window for it.
    SignIn(Remembered),
    /// Sign out (forgets the saved password); keeps it listed.
    SignOut(String),
    /// Sign out and forget the device.
    Remove(String),
    Add,
    Fold(groups::SectionId),
    /// A camera row clicked: select it (and show its page); not placed, just mark the row.
    Pick(ChannelKey),
    /// A camera row double-clicked: watch it alone (placing it first if it isn't).
    Open(ChannelKey),
    /// A camera row's bell clicked: mute or unmute that camera's alerts.
    ToggleAlerts(ChannelKey),
}

/// What [`Confirm`] asks about.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Ask {
    SignOut,
    Remove,
    Restart,
    /// Set its clock, which jumps.
    SetClock(crate::device_clock::Jump),
    /// Delete this user of the device.
    DeleteUser(String),
    /// Delete the event clips on this computer (no device).
    ClearEventClips,
}

/// What is asked for from the sidebar or Settings and done only once the user confirms: one
/// mis-click would otherwise delete a saved password and the device's place in the layouts,
/// stop or mix up its recording, or lock someone out.
struct Confirm {
    /// The device's key prefix.
    prefix: String,
    /// Its name as listed.
    title: String,
    what: Ask,
}

impl Confirm {
    /// The question, what it does, and the button that does it.
    fn text(&self) -> (String, String, &'static str) {
        let (question, detail, verb) = match &self.what {
            Ask::SetClock(jump) => {
                let detail = crate::device_clock::jump_text(*jump, crate::clock::computer_offset());
                return (
                    format!("Set the clock of {}?", self.title),
                    detail,
                    "Set the clock",
                );
            }
            Ask::Remove => (
                format!("Remove {}?", self.title),
                "This signs out, deletes its saved password from the system keychain, and \
                 drops the device and its cameras from nvrlink and its layouts.",
                "Remove",
            ),
            Ask::SignOut => (
                format!("Sign out of {}?", self.title),
                "Its cameras stop until you sign in again, and its saved password is deleted \
                 from the system keychain. It stays listed.",
                "Sign out",
            ),
            Ask::Restart => (
                format!("Restart {}?", self.title),
                "It shows and records nothing until it is back, for everyone who uses it. \
                 That can take a few minutes.",
                "Restart",
            ),
            Ask::ClearEventClips => (
                "Delete the event clips on this computer?".into(),
                "The footage stays on the recorder. While this is on, the events you look at are \
                 downloaded again.",
                "Delete",
            ),
            Ask::DeleteUser(name) => (
                format!("Delete the user {name} from {}?", self.title),
                "Whoever signs in with this name can't use the device any more, in any app.",
                "Delete",
            ),
        };
        (question, detail.to_owned(), verb)
    }
}

/// A yes or no question over the whole window; `verb` is on the button that says yes. None
/// while it is open.
fn ask(ctx: &egui::Context, question: &str, detail: &str, verb: &str) -> Option<bool> {
    let mut answer = None;
    let resp = egui::Modal::new(Id::unique("confirm-device")).show(ctx, |ui| {
        ui.set_max_width(360.0);
        ui.label(egui::RichText::new(question).size(16.0).strong());
        ui.add_space(6.0);
        ui.label(detail);
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            let danger = egui::Button::new(egui::RichText::new(verb).color(Color32::WHITE))
                .fill(Color32::from_rgb(190, 60, 50));
            if ui.add(danger).clicked() {
                answer = Some(true);
            }
            if ui.button("Cancel").clicked() {
                answer = Some(false);
            }
        });
    });
    answer.or_else(|| resp.should_close().then_some(false))
}

/// How a device's cameras' keys start.
pub fn device_prefix(host: &str, port: u16) -> String {
    format!("{host}:{port}/")
}

/// Drag-and-drop payload: a camera, and the slot it was dragged out of (None = sidebar).
#[derive(Clone)]
struct DragChannel {
    key: ChannelKey,
    from_slot: Option<usize>,
}

enum Action {
    /// Open Settings on this camera's own settings.
    CameraSettings(ChannelKey),
    Pin(ChannelKey, Option<Pin>),
    /// Show this camera alone, or back to the grid if one is shown alone.
    ToggleAlone(ChannelKey),
    Swap(usize, usize),
    Place(ChannelKey, usize),
    Remove(usize),
}

pub struct Screenshot {
    pub path: PathBuf,
    pub at: Instant,
    pub requested: bool,
}

/// Command-line overrides applied whenever an arrangement is loaded.
#[derive(Clone, Default)]
pub struct ArrangeOpts {
    pub fresh: bool,
    pub layout: Option<String>,
    pub page: Option<usize>,
}

/// The saved arrangement for `storage_key` (else `fallback`, an older key to carry over),
/// reconciled with `keys` when the cameras are known now (files; devices reconcile one by
/// one as they connect).
pub fn load_arrangement(
    storage: Option<&dyn eframe::Storage>,
    storage_key: &str,
    keys: Option<&[ChannelKey]>,
    fallback: Option<&str>,
    o: &ArrangeOpts,
) -> Arrangement {
    let saved = if o.fresh {
        None
    } else {
        storage.and_then(|s| {
            eframe::get_value::<Arrangement>(s, storage_key)
                .or_else(|| fallback.and_then(|f| eframe::get_value::<Arrangement>(s, f)))
        })
    };
    let mut a = saved.unwrap_or_else(|| Arrangement::new(keys.unwrap_or(&[])));
    // Saved during playback: the app starts in live view.
    a.leave_playback();
    if let Some(k) = keys {
        a.reconcile(k);
    }
    if let Some(l) = &o.layout {
        a.set_preset(l);
    }
    if let Some(p) = o.page {
        a.page = p.min(a.page_count() - 1);
    }
    a
}

/// Grid channels for a signed-in device.
pub fn session_channels(s: &Session, first_id: u64) -> Vec<Channel> {
    s.channels
        .iter()
        .enumerate()
        .map(|(i, &ch)| Channel {
            key: format!("{}ch{ch}", device_prefix(&s.host.to_string(), s.port)),
            name: format!("Channel {}", ch + 1),
            model: None,
            source: Source::Live(s.live_opts(ch)),
            id: first_id + i as u64,
        })
        .collect()
}

/// Where the arrangement of every device's cameras is kept.
pub const ARRANGEMENT_KEY: &str = "arrangement";

/// Where 0.4 and earlier kept a device's arrangement (read once to carry it over).
pub fn old_storage_key(host: &str, port: u16) -> String {
    format!("arrangement:{host}:{port}")
}

pub struct Init {
    pub channels: Vec<Channel>,
    pub arrangement: Arrangement,
    pub storage_key: String,
    /// Show the sign-in screen first (unless saved devices connect by themselves).
    pub login: Option<LoginForm>,
    /// Devices signed in to before (no passwords), most recent first.
    pub known: Vec<Remembered>,
    /// Signed in from the command line.
    pub session: Option<Session>,
    /// `--host` was given: show the form for it rather than connecting saved devices.
    pub host_override: bool,
    pub connect_opts: ConnectOpts,
    /// Switch to playback as soon as there are cameras.
    pub start_playback: bool,
    pub sidebar: bool,
    pub panel_open: bool,
    pub settings: Settings,
    /// `--open-settings`: start on this Settings section.
    pub open_settings: Option<settings_ui::Section>,
    /// `--open-panel`: open the right panel on this tab.
    pub open_panel: Option<RightTab>,
    /// `--stream`: this stream on every tile, overriding the setting and pins.
    pub stream_override: Option<StreamKind>,
    /// From `--hw`: `Off` overrides the setting for this run.
    pub hw: HwMode,
    pub repaint: Repaint,
    pub render_state: egui_wgpu::RenderState,
    pub screenshot: Option<Screenshot>,
    pub test_drag: Option<TestDrag>,
    /// `NVRLINK_FAKE_DEVICES` (test clips only).
    pub fake: Option<fake::Mode>,
    pub rt: tokio::runtime::Runtime,
}

/// Where a scripted test drag starts or ends.
#[derive(Clone, Copy, Debug)]
pub enum DragPoint {
    /// Global slot index (must be on the current page).
    Slot(usize),
    /// Row in the camera sidebar.
    Camera(usize),
    /// The alerts bell of a row in the camera sidebar.
    Bell(usize),
    /// Anywhere on the sidebar (the remove-from-layout drop zone).
    Sidebar,
}

/// Developer aid (`--test-drag`): a mouse drag injected through egui's raw input, so the
/// real drag-and-drop path can be exercised without a human.
pub struct TestDrag {
    pub from: DragPoint,
    /// `None`: only move the pointer to `from` and leave it there (a hover).
    pub to: Option<DragPoint>,
    pub at: Instant,
    step: usize,
}

impl TestDrag {
    /// Parse `FROM>TO` (a drag, or a click when both are the same), or just `FROM` (a
    /// hover); each `slot:N`, `cam:N`, `bell:N` or `sidebar`.
    pub fn parse(spec: &str, at: Instant) -> Result<Self, String> {
        fn point(s: &str) -> Result<DragPoint, String> {
            match s.split_once(':') {
                Some(("slot", n)) => n.parse().map(DragPoint::Slot).map_err(|e| e.to_string()),
                Some(("cam", n)) => n.parse().map(DragPoint::Camera).map_err(|e| e.to_string()),
                Some(("bell", n)) => n.parse().map(DragPoint::Bell).map_err(|e| e.to_string()),
                None if s == "sidebar" => Ok(DragPoint::Sidebar),
                _ => Err(format!(
                    "bad drag point {s:?} (use slot:N, cam:N, bell:N or sidebar)"
                )),
            }
        }
        let (a, b) = match spec.split_once('>') {
            Some((a, b)) => (a, Some(point(b)?)),
            None => (spec, None),
        };
        Ok(Self {
            from: point(a)?,
            to: b,
            at,
            step: 0,
        })
    }
}

pub struct App {
    channels: Vec<Channel>,
    running: HashMap<ChannelKey, Running>,
    /// The pipeline whose camera is heard now.
    heard: Option<Arc<Tile>>,
    /// Digital zoom of the camera shown alone (reset when another camera is shown).
    zoom: crate::zoom::Zoom,
    zoom_for: Option<(ChannelKey, bool)>,
    /// The picture of the camera shown alone, for a snapshot: (camera name, frame,
    /// playback position if any).
    focus_frame: Option<(String, Arc<video::Frame>, Option<i64>)>,
    /// A snapshot being saved or just saved (shown in the toolbar for a while).
    snapshot: Option<SnapshotNotice>,
    /// Clips being saved (downloads from the recorder), shown in the toolbar.
    clips: crate::clips::Clips,
    /// Event clips kept on this computer.
    event_clips: crate::event_clips::EventClips,
    /// The picked event of a test clip that plays from disk, and the playback run it is for.
    sample_pick: Option<(u64, ChannelKey, crate::event_clips::Pick)>,
    /// The playback run `sample_pick` was last looked for.
    sample_seen: Option<u64>,
    /// Pan/tilt of the live camera shown alone (if it has it).
    ptz: Option<crate::ptz::Ptz>,
    ptz_speed: f32,
    /// The Presets menu was open in the last frame.
    ptz_menu_open: bool,
    /// Optical zoom and focus of the selected camera.
    lens: Option<crate::lens::Lens>,
    siren: Option<crate::siren::Siren>,
    /// What each camera last reported about PTZ and talk, for Settings → Devices (the
    /// live objects exist for the selected camera only).
    detected: HashMap<ChannelKey, settings_ui::Detected>,
    /// Hold to talk on the selected live camera (if it has a speaker).
    talk: Option<crate::talk::Talk>,
    /// `NVRLINK_FAKE_TALK` with test clips only: a talk control with nothing behind it
    /// (Some(held)), for offline screenshots.
    fake_talk: Option<bool>,
    /// The name typed for a new preset.
    preset_name: String,
    /// Channel ids whose GPU texture holds a frame.
    has_video: HashSet<u64>,
    arrangement: Arrangement,
    storage_key: String,
    sidebar: bool,
    /// The right-hand panel: alerts in live view, the event list in playback.
    panel_open: bool,
    alerts: Alerts,
    notifier: Notifier,
    /// Tiles flashing for an alert: camera → (kind, until).
    flash: HashMap<ChannelKey, (playback::Kind, Instant)>,
    settings: Settings,
    /// The Settings page is shown instead of the cameras.
    settings_open: bool,
    settings_section: settings_ui::Section,
    /// Settings → Cameras: the camera and tab picked, and that camera's settings.
    camera_view: crate::camera_settings_ui::View,
    camera_settings: Option<CameraSettings>,
    /// The devices' disks, while Settings → Devices is open.
    storage: crate::storage::Storage,
    restarts: crate::restart::Restarts,
    /// The devices' clocks, while Settings → Devices is open.
    clocks: crate::device_clock::Clocks,
    /// The devices' users, where Settings → Devices shows them.
    users: crate::users::Users,
    stream_override: Option<StreamKind>,
    hw: HwMode,
    repaint: Repaint,
    render_state: egui_wgpu::RenderState,
    screenshot: Option<Screenshot>,
    test_drag: Option<TestDrag>,
    /// Last frame's on-screen geometry (used by `--test-drag`).
    slot_rects: Vec<(usize, Rect)>,
    sidebar_rows: Vec<Rect>,
    sidebar_rect: Option<Rect>,
    /// A camera not on the grid, clicked in the sidebar: its row is marked (there's no tile
    /// to select). Cleared when a tile is clicked.
    sidebar_pick: Option<ChannelKey>,
    rt: tokio::runtime::Runtime,
    login: Option<LoginForm>,
    /// Connection details to remember (no password); set after an in-app sign-in.
    remembered: Option<Remembered>,
    connect_opts: ConnectOpts,
    /// Signed-in devices.
    devices: Vec<Device>,
    /// Saved devices signing in in the background.
    connecting: Vec<Connecting>,
    /// Devices that couldn't sign in (prefix → why), shown in the sidebar.
    offline: HashMap<String, Offline>,
    /// Every device signed in to before, most recent first (saved; no passwords).
    known: Vec<Remembered>,
    /// The sign-in form is a window over the app (adding a device).
    login_window: bool,
    /// The devices the form was offered (to notice ones forgotten from it).
    login_offered: Vec<Remembered>,
    /// Couldn't save the password to the keychain (shown in the toolbar until dismissed).
    keychain_error: Option<String>,
    /// Sign out or Remove device, waiting for the user to confirm it.
    confirm: Option<Confirm>,
    /// Ids keep growing across sessions so GPU textures never collide.
    next_id: u64,
    /// Playback state (kept while switching back to live, so its caches survive).
    playback: Option<Playback>,
    playback_on: bool,
    start_playback: bool,
    bandwidth: Bandwidth,
    /// `NVRLINK_FAKE_DEVICES`: fake devices for screenshots; nothing is saved or
    /// connected.
    fake: Option<fake::Mode>,
    /// The AI-label model files (Settings → AI labels).
    model: ModelManager,
    // --- AI labels (#11) ---
    /// nvrlink's own labels for cameras without (or with unwanted) built-in AI.
    labeler: Labeler,
    /// "Always watch": cameras whose movement nvrlink looks for itself.
    watcher: crate::watch::Watcher,
    /// When the merger was last given the time.
    label_tick: Instant,
    /// What the AI checks saw: the latest per camera and one per alert.
    evidence: crate::evidence::EvidenceStore,
    /// The checks judged in this frame's `process_alerts`, so the alert they open can pick
    /// its evidence up in `apply_edge`.
    just_judged: HashMap<ChannelKey, Arc<crate::evidence::Evidence>>,
    /// Textures of the alert list's thumbnails, by alert id.
    thumbs: crate::evidence::Lru<u64, egui::TextureHandle>,
    /// The enlarged detection window, when open.
    detail: Option<crate::evidence_ui::Detail>,
    /// Which tab the right panel shows in live mode, and what the Tune AI tab keeps.
    right_tab: RightTab,
    tune: crate::tune_ui::TuneUi,
    /// `NVRLINK_FAKE_LABELS` (test clips only).
    fake_labels: Option<FakeLabels>,
    /// Which of eframe's passes came without a `ui` (see [`eframe::App::logic`] below).
    unseen: Unseen,
    /// While the window is out of sight: since when, and the media bytes and sound
    /// packets counted by then. For the log line when it shows again.
    hidden: Option<(Instant, u64, u64)>,
}

/// `NVRLINK_FAKE_LABELS`: the first test clip counts as a camera with no built-in AI, the
/// second as one with AI, and a motion start is injected for the first.
struct FakeLabels {
    /// When to inject the motion (once).
    inject_at: Option<Instant>,
    /// `NVRLINK_FAKE_ENLARGE=1`: open the first alert picture's detail window once.
    enlarge: bool,
}

/// Tells from eframe's calls whether the window is being drawn.
///
/// eframe calls `logic` in every pass and `ui` only when it will show the result. It
/// skips `ui` for a window that is minimized or covered, and also when the system simply
/// stopped asking for frames (a Wayland compositor does that for a window on another
/// workspace, and reports nothing). So the passes without a `ui` are counted here
/// instead of asking the system why.
struct Unseen {
    /// `ui` ran since the last `logic`.
    ui_ran: bool,
    /// Passes in a row that ended without a `ui`.
    passes: u32,
    /// `logic` already let go of held controls in this pass.
    released: bool,
}

/// What a `logic` call should do about a window that isn't being drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UnseenWork {
    /// Do the frame's upkeep here: no `ui` did it in the last pass, or none is coming.
    upkeep: bool,
    /// Let go of controls that are held down (a pan/tilt move, talk). Only once the
    /// window is surely not drawn: one pass without a `ui` also happens to a visible
    /// window whose redraw came late, and must not cut a move the user is holding.
    release: bool,
}

impl Default for Unseen {
    fn default() -> Self {
        Self {
            // The first `logic` has no pass before it that could have missed its `ui`.
            ui_ran: true,
            passes: 0,
            released: false,
        }
    }
}

impl Unseen {
    /// A `ui` pass runs. True when it should let go of controls that were not drawn last
    /// time; not when this pass's `logic` did so already: doing it twice, with nothing
    /// drawn in between, lets go of one that is still held.
    fn ui(&mut self) -> bool {
        self.ui_ran = true;
        !std::mem::replace(&mut self.released, false)
    }

    /// A `logic` call began. `reported`: the system says the window is hidden, so no
    /// `ui` follows in this pass and there is no need to wait for the count.
    fn logic(&mut self, reported: bool) -> UnseenWork {
        if std::mem::replace(&mut self.ui_ran, false) {
            self.passes = 0;
        } else {
            self.passes = self.passes.saturating_add(1);
        }
        self.released = reported || self.passes >= 2;
        UnseenWork {
            upkeep: reported || self.passes >= 1,
            release: self.released,
        }
    }
}

/// Incoming stream bandwidth, measured once a second from the pipelines' byte counters.
#[derive(Default)]
struct Bandwidth {
    since: Option<Instant>,
    /// Pipeline key → its tile, and the tile's bytes at the last sample.
    last: HashMap<String, (std::sync::Weak<Tile>, u64)>,
    /// Pipeline key → bits per second.
    rates: HashMap<String, f64>,
    total: f64,
    /// Media bytes received since the app started, over every pipeline there has been
    /// (a pipeline that ends takes its own counter with it; this one only grows).
    received: u64,
}

impl Bandwidth {
    fn sample(&mut self, running: &HashMap<ChannelKey, Running>) {
        let now = Instant::now();
        let since = *self.since.get_or_insert(now);
        let dt = (now - since).as_secs_f64();
        if dt < 1.0 {
            return;
        }
        self.since = Some(now);
        let mut rates = HashMap::new();
        let mut last = HashMap::new();
        for (key, r) in running {
            let b = r.tile.bytes();
            if b == 0 {
                continue; // file replays, or nothing received yet
            }
            match self.last.get(key) {
                Some((tile, prev)) => {
                    // One that restarted has a new tile, which counts from 0.
                    let same = std::ptr::eq(tile.as_ptr(), Arc::as_ptr(&r.tile));
                    let more = b.saturating_sub(if same { *prev } else { 0 });
                    rates.insert(key.clone(), more as f64 * 8.0 / dt);
                    self.received += more;
                }
                // A pipeline seen for the first time: all it has received so far.
                None => self.received += b,
            }
            last.insert(key.clone(), (Arc::downgrade(&r.tile), b));
        }
        self.total = rates.values().sum();
        self.rates = rates;
        self.last = last;
    }
}

/// Ask a device for each channel's camera name and model, and its own name, in the
/// background.
fn fetch_names(
    rt: &tokio::runtime::Handle,
    repaint: Repaint,
    opts: LiveOpts,
    channels: Vec<u8>,
) -> NamesInbox {
    let inbox: NamesInbox = Arc::default();
    let out = inbox.clone();
    rt.spawn(async move {
        let cam = match pipeline::connect(&opts).await {
            Ok(c) => c,
            Err(e) => {
                log::info!("camera names: {e:#}");
                return;
            }
        };
        let mut found = HashMap::new();
        for &ch in &channels {
            match cam.channel_info(ch).await {
                Ok(info) if !info.name.trim().is_empty() => {
                    found.insert(ch, (info.name.trim().to_owned(), info.model));
                }
                Ok(_) => {}
                Err(e) => log::debug!("camera name for channel {ch}: {e}"),
            }
        }
        // The device's own name. A camera on its own (not behind a recorder) has no
        // channel info: its device name is the camera's name.
        let device = match cam.version().await {
            Ok(v) => Some((v.name.trim().to_owned(), v.model)),
            Err(e) => {
                log::debug!("device name: {e}");
                None
            }
        };
        if channels.len() == 1
            && found.is_empty()
            && let Some((name, model)) = device.clone().filter(|(n, _)| !n.is_empty())
        {
            found.insert(channels[0], (name, model));
        }
        *out.lock().unwrap() = Some((found, device.map(|(n, _)| n)));
        repaint();
    });
    inbox
}

/// The tile warning for a connection whose video isn't encrypted (`None` when it is, or
/// before sign-in reports anything). Plain `Aes` says so specifically: commands are
/// encrypted there but the video is not.
fn encryption_warning(e: Option<Encryption>) -> Option<&'static str> {
    match e {
        Some(e) if pipeline::video_encrypted(e) => None,
        Some(Encryption::Aes) => Some("⚠ VIDEO NOT ENCRYPTED"),
        Some(_) => Some("⚠ NOT ENCRYPTED"),
        None => None,
    }
}

/// The stream details at the bottom of a tile: "H.264 1920×1080 · 15 fps · VideoToolbox ·
/// 850 kbit/s", plus the encryption warning when the video isn't encrypted. Encryption
/// itself is listed per device in Settings → Devices, not here.
fn tile_info_line(
    codec: Option<&str>,
    (w, h): (u32, u32),
    fps: f32,
    backend: Option<&str>,
    bps: Option<f64>,
    encryption: Option<Encryption>,
) -> String {
    let mut info = format!(
        "{} {w}×{h} · {fps:.0} fps · {}",
        codec.unwrap_or("?"),
        backend.unwrap_or("?")
    );
    if let Some(bps) = bps {
        info.push_str(&format!(" · {}", bitrate(bps)));
    }
    if let Some(warning) = encryption_warning(encryption) {
        info.push_str(&format!(" · {warning}"));
    }
    info
}

/// "850 kbit/s" / "2.4 Mbit/s"
fn bitrate(bps: f64) -> String {
    // Compare the rounded value, so 999.7 kbit/s reads "1.0 Mbit/s", not "1000 kbit/s".
    if (bps / 1000.0).round() >= 1000.0 {
        format!("{:.1} Mbit/s", bps / 1_000_000.0)
    } else {
        format!("{:.0} kbit/s", bps / 1000.0)
    }
}

/// Whether a control is drawn: Show always, Hide never, Auto when the camera can.
fn control_shown(mode: ControlMode, detected: bool) -> bool {
    match mode {
        ControlMode::Show => true,
        ControlMode::Hide => false,
        ControlMode::Auto => detected,
    }
}

impl App {
    pub fn new(init: Init) -> Self {
        let next_id = init.channels.len() as u64;
        // (A screenshot shows nothing of whoever uses the app, and changes nothing.)
        let sample = !init.channels.is_empty();
        let event_clips = crate::event_clips::EventClips::new(
            init.rt.handle(),
            init.repaint.clone(),
            crate::event_clips::folder(sample).filter(|_| init.screenshot.is_none()),
        );
        let streams = crate::streams::Streams::default();
        let labeler = Labeler::new(
            init.rt.handle().clone(),
            init.repaint.clone(),
            streams.clone(),
        );
        let watcher =
            crate::watch::Watcher::new(init.rt.handle().clone(), init.repaint.clone(), streams);
        let mut app = Self {
            login: init.login,
            remembered: None,
            connect_opts: init.connect_opts,
            devices: Vec::new(),
            connecting: Vec::new(),
            offline: HashMap::new(),
            known: init.known,
            login_window: false,
            login_offered: Vec::new(),
            keychain_error: None,
            confirm: None,
            next_id,
            playback: None,
            playback_on: false,
            start_playback: init.start_playback,
            bandwidth: Bandwidth::default(),
            fake: init.fake,
            model: ModelManager::new(),
            labeler,
            watcher,
            label_tick: Instant::now(),
            evidence: Default::default(),
            just_judged: HashMap::new(),
            thumbs: crate::evidence::Lru::new(THUMBS_MAX),
            detail: None,
            right_tab: init.open_panel.unwrap_or_default(),
            tune: Default::default(),
            fake_labels: None,
            unseen: Unseen::default(),
            hidden: None,
            channels: init.channels,
            running: HashMap::new(),
            heard: None,
            zoom: Default::default(),
            zoom_for: None,
            focus_frame: None,
            snapshot: None,
            clips: Default::default(),
            event_clips,
            sample_pick: None,
            sample_seen: None,
            ptz: None,
            lens: None,
            siren: None,
            ptz_speed: crate::ptz::DEFAULT_SPEED,
            ptz_menu_open: false,
            detected: HashMap::new(),
            talk: None,
            fake_talk: None,
            preset_name: String::new(),
            has_video: HashSet::new(),
            arrangement: init.arrangement,
            storage_key: init.storage_key,
            sidebar: init.sidebar,
            panel_open: init.panel_open || init.open_panel.is_some(),
            alerts: Alerts::default(),
            notifier: Notifier::new(),
            flash: HashMap::new(),
            settings: init.settings,
            settings_open: init.open_settings.is_some(),
            settings_section: init.open_settings.unwrap_or_default(),
            camera_view: Default::default(),
            camera_settings: None,
            storage: Default::default(),
            restarts: Default::default(),
            clocks: Default::default(),
            users: Default::default(),
            stream_override: init.stream_override,
            hw: init.hw,
            repaint: init.repaint,
            render_state: init.render_state,
            screenshot: init.screenshot,
            test_drag: init.test_drag,
            slot_rects: Vec::new(),
            sidebar_rows: Vec::new(),
            sidebar_rect: None,
            sidebar_pick: None,
            rt: init.rt,
        };
        if let Some(s) = init.session {
            // Signed in from the command line.
            let info = s.remembered("");
            app.add_device(s, info);
        } else if app.login.is_some() && !init.host_override {
            login::expire_saved(
                &mut app.known,
                creds::now_secs(),
                &mut login::keychain_forget,
            );
            // Saved devices with a saved password connect by themselves; the sign-in form
            // is only for when there are none.
            for info in app.known.clone() {
                if let Some(rx) = login::sign_in_saved(
                    app.rt.handle(),
                    app.repaint.clone(),
                    &info,
                    &app.known,
                    app.connect_opts,
                ) {
                    app.connecting.push(Connecting { info, rx });
                }
            }
            // Remembered devices: the normal window, listing them in the sidebar (those
            // without a saved password sign in from there).
            if !app.known.is_empty() {
                app.login = None;
            }
        }
        if let Some(f) = app.login.take() {
            app.login_offered = app.known.clone();
            app.login = Some(f.with_devices(app.known.clone()));
        }
        // Offline screenshots of the found-devices list (fake entries, no network). The
        // remembered devices are left out of the window so no real address shows.
        // Offline screenshots of the talk control: only when every camera is a test clip,
        // so nothing real can get a fake control. The first clip is selected (its tile gets
        // the control); with `NVRLINK_FAKE_TALK_GRID=1` it stays in the grid, else it opens
        // alone.
        if let Some(held) = crate::talk::fake_mode()
            && !app.channels.is_empty()
            && app
                .channels
                .iter()
                .all(|c| matches!(c.source, Source::File { .. }))
        {
            app.fake_talk = Some(held);
            let first = app.channels[0].key.clone();
            if std::env::var("NVRLINK_FAKE_TALK_GRID").is_ok_and(|v| v == "1") {
                app.arrangement.select(&first);
            } else {
                app.arrangement.focus_on(&first);
            }
        }
        if let Some(mode) = app.fake {
            app.install_fake_devices(mode);
            app.install_fake_labels();
        }
        // Test clips start afresh. Else: what a device left behind that was removed while its
        // clips couldn't be deleted.
        let s = &app.settings.event_clips;
        app.event_clips.configure(s.on, s.size_gb);
        if sample {
            app.event_clips.clear();
        } else {
            let known = app.known.iter().map(|k| device_prefix(&k.host, k.port));
            app.event_clips.only_devices(known.collect());
        }
        app.start_model_check();
        if crate::discover::fake_enabled() && app.login.is_none() {
            app.open_add_device(None, None);
            app.login_offered.clear();
            app.login = app.login.take().map(|f| f.with_devices(Vec::new()));
        }
        app
    }

    /// `NVRLINK_FAKE_DEVICES`: list the fake devices instead of the saved ones (which are
    /// never shown, so no real address appears), with no connection behind any of them.
    fn install_fake_devices(&mut self, mode: fake::Mode) {
        let devices = fake::devices(self.channels.len());
        self.known.clear();
        // The real last connection would come back as the sign-in form's device (and sign
        // in by itself) once every fake device is removed.
        self.remembered = None;
        for d in &devices {
            let prefix = device_prefix(&d.info.host, d.info.port);
            match &d.state {
                fake::State::Connected(encryption) => {
                    let guard = pipeline::LoginGuard::new(false);
                    guard.note_encryption(*encryption);
                    self.devices.push(Device {
                        info: d.info.clone(),
                        guard,
                        prefix,
                        alert_service: None,
                        names: None,
                    });
                }
                fake::State::WontEncrypt => {
                    self.offline.insert(prefix, Offline::wont_encrypt());
                }
                fake::State::SignedOut => {}
            }
            self.known.push(d.info.clone());
        }
        self.settings.alerts.set_camera(&fake::muted_key(), false);
        // A sign-in form built before this (from the real last connection) would show a
        // real address and connect for real: replace it with an offline one over the fake
        // devices.
        if self.login.is_some() {
            self.login_offered = self.known.clone();
            self.login = Some(
                LoginForm::new(Remembered::default(), self.connect_opts)
                    .with_devices(self.known.clone())
                    .offline(),
            );
        }
        if mode == fake::Mode::Offer
            && let Some(d) = devices.iter().find(|d| d.state == fake::State::WontEncrypt)
        {
            self.open_unencrypted_offer(d.info.clone());
        }
    }

    /// A device signed in: add its cameras (replacing it if it was there already).
    fn add_device(&mut self, session: Session, mut info: Remembered) {
        let prefix = device_prefix(&session.host.to_string(), session.port);
        if self.devices.iter().any(|d| d.prefix == prefix) {
            self.remove_device(&prefix, false, false);
        }
        if let Some(k) = self.known.iter().find(|k| k.same_device(&info))
            && info.label.is_empty()
        {
            info.label = k.label.clone();
        }
        info.channel_count = session.channels.len();
        let channels = session_channels(&session, self.next_id);
        self.next_id += channels.len() as u64;
        let keys: Vec<ChannelKey> = channels.iter().map(|c| c.key.clone()).collect();
        let names = Some(fetch_names(
            self.rt.handle(),
            self.repaint.clone(),
            session.live_opts(0),
            session.channels.clone(),
        ));
        self.channels.extend(channels);
        self.arrangement.reconcile_device(&prefix, &keys);
        self.offline.remove(&prefix);
        self.connecting.retain(|c| !c.info.same_device(&info));
        let signed_in: Vec<Remembered> = self.devices.iter().map(|d| d.info.clone()).collect();
        let mut forget = self.keychain_forget();
        login::upsert(
            &mut self.known,
            info.clone(),
            |d| signed_in.iter().any(|s| s.same_device(d)),
            &mut forget,
        );
        // The list decides the exception (`upsert`), never the copy that signed in.
        info.allow_unencrypted = self.known.first().is_some_and(|k| k.allow_unencrypted);
        self.remembered = Some(info.clone());
        self.devices.push(Device {
            info,
            guard: session.guard.clone(),
            prefix,
            alert_service: None,
            names,
        });
        self.reset_playback();
    }

    /// Stop and disconnect a device. `forget_password`: delete its saved password (Sign
    /// out); `forget_device`: drop it from the device list and the layout too.
    fn remove_device(&mut self, prefix: &str, forget_password: bool, forget_device: bool) {
        if let Some(i) = self.devices.iter().position(|d| d.prefix == prefix) {
            let mut d = self.devices.remove(i);
            if let Some(svc) = d.alert_service.take() {
                self.alerts.close_open(prefix, svc.now_local());
            }
            self.labeler.forget_device(prefix);
            self.evidence.forget_device(prefix);
            // What Auto found for its cameras: asked again when it's next connected.
            self.detected.retain(|k, _| !k.starts_with(prefix));
            // Its pipelines stop now (before the connection closes under them).
            for (k, r) in &self.running {
                if k.starts_with(prefix) {
                    r.tile.stop();
                }
            }
            self.running.retain(|k, _| !k.starts_with(prefix));
            let gone: HashSet<u64> = self
                .channels
                .iter()
                .filter(|c| c.key.starts_with(prefix))
                .flat_map(|c| [c.id, c.id + playback::ID_BASE])
                .collect();
            self.has_video.retain(|id| !gone.contains(id));
            if let Some(r) = self
                .render_state
                .renderer
                .write()
                .callback_resources
                .get_mut::<VideoRenderer>()
            {
                r.retain(|id| !gone.contains(&id));
            }
            self.channels.retain(|c| !c.key.starts_with(prefix));
            self.flash.retain(|k, _| !k.starts_with(prefix));
            if self.heard.as_ref().is_some_and(|t| t.stopped()) {
                self.heard = None;
            }
            let g = d.guard.clone();
            self.rt.spawn(async move { g.disconnect().await });
        }
        self.connecting
            .retain(|c| device_prefix(&c.info.host, c.info.port) != prefix);
        let is = |r: &Remembered| device_prefix(&r.host, r.port) == prefix;
        let mut forget = self.keychain_forget();
        if forget_password {
            login::forget_saved_password(&mut self.known, &mut self.remembered, is, &mut forget);
        }
        if forget_device {
            login::forget_device(&mut self.known, &mut self.remembered, is, &mut forget);
            self.arrangement.remove_device(prefix);
            self.event_clips.forget_device(prefix);
            self.offline.remove(prefix);
        }
        self.reset_playback();
        self.show_login_if_alone();
    }

    /// Deletes a device's saved password from the keychain; with fake devices nothing
    /// (they have no entry, and fake mode touches no keychain).
    fn keychain_forget(&self) -> fn(&Remembered) {
        if self.fake.is_some() {
            |_| {}
        } else {
            login::keychain_forget
        }
    }

    /// Playback follows the cameras: start it again when devices come or go.
    fn reset_playback(&mut self) {
        if self.playback.take().is_some() && self.playback_on {
            self.playback_on = false;
            self.arrangement.leave_playback();
            if !self.cameras().is_empty() {
                self.enter_playback();
            }
        }
    }

    /// No devices at all (none remembered, none signed in, no files): the sign-in screen.
    /// Remembered devices that aren't signed in stay in the sidebar instead, where they
    /// sign in from.
    fn show_login_if_alone(&mut self) {
        if !(self.devices.is_empty()
            && self.connecting.is_empty()
            && self.channels.is_empty()
            && self.known.is_empty())
        {
            return;
        }
        let was_window = std::mem::take(&mut self.login_window);
        if self.login.is_some() && !was_window {
            return;
        }
        let why = self.known.iter().find_map(|k| {
            let e = self.offline.get(&device_prefix(&k.host, k.port))?;
            Some(format!("{}: {}", k.title(), e.why))
        });
        let r = self
            .remembered
            .clone()
            .or_else(|| self.known.first().cloned())
            .unwrap_or_default();
        self.login_offered = self.known.clone();
        let mut form = LoginForm::new(r, self.connect_opts).with_devices(self.known.clone());
        if self.fake.is_some() {
            form = form.offline();
        }
        self.login = Some(match why {
            Some(e) => form.with_error(e),
            None => form,
        });
    }

    /// The Add device window (`prefill`: a device to sign in to again, with `error`).
    fn open_add_device(&mut self, prefill: Option<Remembered>, error: Option<String>) {
        self.open_add_device_with(prefill, error, false);
    }

    /// `open_add_device`; `keep_saved`: the saved password stays usable for the retry
    /// (the encryption offer, where it was never sent). Everywhere else the window asks
    /// for the password: after a rejection it has just been deleted.
    fn open_add_device_with(
        &mut self,
        prefill: Option<Remembered>,
        error: Option<String>,
        keep_saved: bool,
    ) {
        let offered: Vec<Remembered> = self
            .known
            .iter()
            .filter(|k| {
                !self
                    .devices
                    .iter()
                    .any(|d| d.prefix == device_prefix(&k.host, k.port))
            })
            .cloned()
            .collect();
        let mut r = prefill.unwrap_or_default();
        // The window never signs in by itself: with `keep_saved` the error stops it
        // (`with_error`).
        if !(keep_saved && error.is_some()) {
            r.saved_password = false;
        }
        let mut form = LoginForm::new(r, self.connect_opts)
            .compact()
            .with_devices(offered.clone())
            .with_added(&self.known);
        if let Some(e) = error {
            form = form.with_error(e);
        }
        if self.fake.is_some() {
            form = form.offline();
        }
        self.login_offered = offered;
        self.login = Some(form);
        self.login_window = true;
    }

    /// The Add device window for a saved device that refused encryption, offering to
    /// connect it without.
    fn open_unencrypted_offer(&mut self, info: Remembered) {
        let msg = format!("{}: {}.", info.title(), login::WONT_ENCRYPT);
        // Its flag may come from a copy: what the list says now counts.
        let saved = self
            .known
            .iter()
            .any(|k| k.same_device(&info) && k.saved_password);
        let info = Remembered {
            saved_password: saved,
            ..info
        };
        self.open_add_device_with(Some(info), Some(msg), true);
        self.login = self.login.take().map(LoginForm::with_unencrypted_offer);
    }

    /// Remove exception (Settings → Devices): the device must encrypt again. A session
    /// running without encryption ends now, keeping its saved password, so its next
    /// sign-in asks again; one that is encrypted after all carries on (user's call, Q2),
    /// requiring AES on its reconnects (Q-R1). A sign-in under way is checked when it ends
    /// (`poll_devices`); an open form reads the list every frame. With
    /// `--allow-unencrypted` every device may skip encryption this run anyway, so only the
    /// saved exception goes.
    fn forget_unencrypted(&mut self, prefix: &str) {
        login::forget_unencrypted(&mut self.known, &mut self.remembered, |r| {
            device_prefix(&r.host, r.port) == prefix
        });
        if self.connect_opts.allow_weak {
            return;
        }
        let Some(d) = self.devices.iter().find(|d| d.prefix == prefix) else {
            return;
        };
        match login::recheck(false, d.guard.encryption()) {
            login::Recheck::Keep => {}
            login::Recheck::RequireAes => d.guard.require_aes(),
            login::Recheck::Refuse => self.remove_device(prefix, false, false),
        }
    }

    /// Sign in to a saved device again (its saved password), or open the form for it.
    fn reconnect(&mut self, info: Remembered) {
        let prefix = device_prefix(&info.host, info.port);
        // It refused encryption last time: retrying would fail the same way, so ask (unless
        // it has been allowed since).
        if self.offline.get(&prefix).is_some_and(|o| o.unencrypted)
            && !login::allows_unencrypted(
                self.connect_opts.allow_weak,
                &self.known,
                &info.host,
                info.port,
            )
        {
            self.open_unencrypted_offer(info);
            return;
        }
        if self.fake.is_some() {
            log::info!("fake devices: not signing in to {}", info.title());
            return;
        }
        match login::sign_in_saved(
            self.rt.handle(),
            self.repaint.clone(),
            &info,
            &self.known,
            self.connect_opts,
        ) {
            Some(rx) => {
                self.offline.remove(&device_prefix(&info.host, info.port));
                self.connecting.push(Connecting { info, rx });
            }
            None => self.open_add_device(Some(info), None),
        }
    }

    /// Saved devices that finished signing in (or failed), and devices that rejected the
    /// password while signed in.
    fn poll_devices(&mut self) {
        let mut done = Vec::new();
        for (i, c) in self.connecting.iter().enumerate() {
            match c.rx.try_recv() {
                Ok(r) => done.push((i, Some(r))),
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => done.push((i, None)),
            }
        }
        for (i, r) in done.into_iter().rev() {
            let mut c = self.connecting.remove(i);
            let prefix = device_prefix(&c.info.host, c.info.port);
            match r {
                Some(Ok(session)) => {
                    let allowed = login::allows_unencrypted(
                        self.connect_opts.allow_weak,
                        &self.known,
                        &c.info.host,
                        c.info.port,
                    );
                    match login::recheck(allowed, session.guard.encryption()) {
                        login::Recheck::Keep => {}
                        login::Recheck::RequireAes => session.guard.require_aes(),
                        login::Recheck::Refuse => {
                            // Signed in unencrypted on an exception removed meanwhile.
                            let g = session.guard.clone();
                            self.rt.spawn(async move { g.disconnect().await });
                            self.offline.insert(prefix, Offline::wont_encrypt());
                            if self.login.is_none() {
                                self.open_unencrypted_offer(c.info);
                            }
                            continue;
                        }
                    }
                    c.info.last_sign_in = creds::now_secs();
                    self.add_device(session, c.info);
                }
                Some(Err(e)) => {
                    if e.rejected() {
                        // The saved password no longer works: delete it (and never try it
                        // again: devices lock the account after a few wrong passwords).
                        let mut forget = self.keychain_forget();
                        login::forget_saved_password(
                            &mut self.known,
                            &mut self.remembered,
                            |r| r.same_device(&c.info),
                            &mut forget,
                        );
                    }
                    if e.kind == login::ErrorKind::Unencrypted {
                        self.offline.insert(prefix, Offline::wont_encrypt());
                        if self.login.is_none() {
                            self.open_unencrypted_offer(c.info);
                        }
                    } else {
                        self.offline.insert(prefix, Offline::because(e.msg));
                    }
                }
                None => {
                    self.offline
                        .insert(prefix, Offline::because("Signing in was interrupted"));
                }
            }
        }
        // A device that rejects the password (changed while signed in?) stops trying:
        // sign in to it again; the others carry on.
        let rejected: Vec<Remembered> = self
            .devices
            .iter()
            .filter(|d| d.guard.rejected())
            .map(|d| d.info.clone())
            .collect();
        for mut info in rejected {
            let prefix = device_prefix(&info.host, info.port);
            self.remove_device(&prefix, true, false);
            // Just deleted: the window must ask for the password, not offer "saved".
            info.saved_password = false;
            let msg = "The device rejected the password (was it changed?). Please sign in again.";
            self.offline.insert(prefix, Offline::because(msg));
            if self.login.is_none() {
                self.open_add_device(Some(info), Some(msg.to_owned()));
            }
        }
        // A session that refused AES on a reconnect (its exception removed, or a device
        // that stopped encrypting): its tiles have stopped; sign it out and offer, as at
        // sign-in. The saved password stays: it was never sent.
        let refused: Vec<Remembered> = self
            .devices
            .iter()
            .filter(|d| d.guard.refused_encryption())
            .map(|d| d.info.clone())
            .collect();
        for info in refused {
            let prefix = device_prefix(&info.host, info.port);
            self.remove_device(&prefix, false, false);
            self.offline.insert(prefix, Offline::wont_encrypt());
            if self.login.is_none() {
                self.open_unencrypted_offer(info);
            }
        }
        if self.connecting.is_empty() {
            self.show_login_if_alone();
        }
    }

    /// Apply camera names once they have arrived (and the devices' own names).
    fn take_names(&mut self) {
        for d in &mut self.devices {
            let Some((found, label)) = d.names.as_ref().and_then(|n| n.lock().unwrap().take())
            else {
                continue;
            };
            d.names = None;
            let single = self
                .channels
                .iter()
                .filter(|c| c.key.starts_with(&d.prefix))
                .count()
                == 1;
            for c in &mut self.channels {
                if let Source::Live(o) = &c.source
                    && c.key.starts_with(&d.prefix)
                    && let Some((name, model)) = found.get(&o.channel)
                {
                    c.name = name.clone();
                    c.model = model.clone();
                }
            }
            // A camera on its own is called by its camera's name; a recorder by its own.
            let label = if single {
                found.get(&0).map(|(n, _)| n.clone()).or(label)
            } else {
                label
            };
            if let Some(l) = label.filter(|l| !l.is_empty()) {
                d.info.label = l.clone();
                for k in &mut self.known {
                    if k.same_device(&d.info) {
                        k.label = l.clone();
                    }
                }
            }
        }
    }

    /// Hardware decoding: off when `--hw off` was given or the setting is off.
    fn hw_mode(&self) -> HwMode {
        match self.hw {
            HwMode::Off => HwMode::Off,
            _ if !self.settings.video.hw_decoding => HwMode::Off,
            hw => hw,
        }
    }

    /// Ask the connected devices for their disks and clocks when Settings → Devices is first
    /// shown.
    fn sync_device_pages(&mut self, listed: &[SidebarDevice]) {
        if self.settings_section != settings_ui::Section::Account {
            self.storage = Default::default();
            self.clocks.leave();
            return;
        }
        let connected = |p: &str| {
            let mut all = listed.iter();
            all.any(|d| d.prefix == p && matches!(d.state, DeviceState::Connected))
        };
        let mut storage = std::mem::take(&mut self.storage);
        let mut clocks = std::mem::take(&mut self.clocks);
        storage.retain(connected);
        clocks.retain(connected);
        for d in listed.iter().filter(|d| connected(&d.prefix)) {
            storage.read(self.rt.handle(), &self.repaint, &d.prefix, || {
                if self.fake.is_some() {
                    return Some(crate::storage::sample(d.info.channel_count > 1));
                }
                self.device_opts(&d.prefix)
                    .map(crate::storage::Source::Device)
            });
            clocks.read(self.rt.handle(), &self.repaint, &d.prefix, || {
                self.clock_source(&d.prefix)
            });
        }
        self.storage = storage;
        self.clocks = clocks;
    }

    fn clock_source(&self, prefix: &str) -> Option<crate::device_clock::Source> {
        if self.fake.is_some() {
            return Some(crate::device_clock::sample(self.is_recorder(prefix)));
        }
        self.device_opts(prefix)
            .map(crate::device_clock::Source::Device)
    }

    /// Set a signed-in device's clock. `agreed`: the user said yes to a big jump.
    fn set_clock(&mut self, prefix: &str, agreed: bool) {
        // Signed out meanwhile: nothing to set.
        let Some(source) = self.clock_source(prefix) else {
            return;
        };
        self.clocks
            .set(self.rt.handle(), &self.repaint, prefix, source, agreed);
    }

    /// A device's times mean something else since its clock was set: what playback has looked
    /// up is out of date, and what it plays is placed by the old time.
    fn follow_set_clocks(&mut self) {
        // All of them, not only the first.
        let moved = self.devices.iter().filter(|d| d.guard.take_offset_moved());
        if moved.count() == 0 {
            return;
        }
        log::info!("a device's clock was set: playback starts again");
        self.running.retain(|key, r| {
            let keep = !key.contains('@');
            if !keep {
                r.tile.stop();
            }
            keep
        });
        self.reset_playback();
    }

    /// Show the users of a device only while its page is open (`shown`) and it is signed in.
    fn sync_users(&mut self, ctx: &egui::Context, shown: bool) {
        if !shown {
            self.users.leave(ctx);
        }
        if self.users.is_empty() {
            return;
        }
        let listed = self.sidebar_devices();
        self.users.retain(ctx, |p| {
            let mut all = listed.iter();
            all.any(|d| d.prefix == p && matches!(d.state, DeviceState::Connected))
        });
    }

    /// Ask a signed-in device for its users.
    fn open_users(&mut self, prefix: &str) {
        let source = if self.fake.is_some() {
            Some(crate::users::sample())
        } else {
            self.device_opts(prefix).map(crate::users::Source::Device)
        };
        let Some(source) = source else { return };
        let rt = self.rt.handle();
        self.users.open(rt, &self.repaint, prefix, source);
    }

    /// Restart a signed-in device: the user has said yes.
    fn restart_device(&mut self, prefix: &str) {
        let target = if self.fake.is_some() {
            Some(crate::restart::sample())
        } else {
            self.device_opts(prefix).map(crate::restart::Target::Device)
        };
        // Signed out meanwhile: nothing to restart.
        let Some(target) = target else { return };
        self.restarts
            .start(self.rt.handle(), self.repaint.clone(), prefix, target);
    }

    /// The connection to a signed-in device, by way of its first camera.
    fn device_opts(&self, prefix: &str) -> Option<LiveOpts> {
        self.channels
            .iter()
            .filter(|c| c.key.starts_with(prefix))
            .find_map(|c| match &c.source {
                Source::Live(o) => Some(o.clone()),
                _ => None,
            })
    }

    fn settings_page(&mut self, ui: &mut egui::Ui) {
        let listed = self.sidebar_devices();
        self.sync_device_pages(&listed);
        let shown = self.settings_section == settings_ui::Section::Account;
        self.sync_users(ui.ctx(), shown);
        let devices: Vec<settings_ui::DeviceRow> = listed
            .iter()
            .map(|d| settings_ui::DeviceRow {
                prefix: d.prefix.clone(),
                title: d.info.title(),
                user: d.info.user.clone(),
                state: match &d.state {
                    DeviceState::Connected => settings_ui::RowState::Connected,
                    DeviceState::Connecting => settings_ui::RowState::SigningIn,
                    DeviceState::Offline(why) => settings_ui::RowState::Offline(why.clone()),
                    DeviceState::SignedOut => settings_ui::RowState::SignedOut,
                },
                encryption: self
                    .devices
                    .iter()
                    .find(|x| x.prefix == d.prefix)
                    .and_then(|x| x.guard.encryption()),
                unencrypted_allowed: self
                    .known
                    .iter()
                    .any(|k| k.allow_unencrypted && device_prefix(&k.host, k.port) == d.prefix),
                storage: self.storage.get(&d.prefix),
                restart: self.restarts.get(&d.prefix),
                clock: self.clocks.get(&d.prefix),
            })
            .collect();
        let files_only = self.devices.is_empty() && !self.channels.is_empty();
        let fake_model = settings_ui::fake_model(files_only || self.fake.is_some());
        let cameras: Vec<settings_ui::Camera> = self
            .channels
            .iter()
            .filter(|c| !c.is_file())
            .enumerate()
            .map(|(i, c)| settings_ui::Camera {
                key: c.key.clone(),
                name: c.name.clone(),
                model: c.model.clone(),
                pin: self.arrangement.pins.get(&c.key).copied(),
                ai: match fake_model {
                    Some(_) => settings_ui::FakeModel::caps(i),
                    None => self.camera_ai(&c.key),
                },
            })
            .collect();
        self.model_frame(ui.ctx());
        let cx = settings_ui::Context {
            devices: &devices,
            files_only,
            cameras: &cameras,
            hw_forced_off: matches!(self.hw, HwMode::Off),
            alert_status: {
                let mut v = Vec::new();
                for d in &self.devices {
                    if let Some(svc) = &d.alert_service {
                        v.push(if self.devices.len() > 1 {
                            format!("Alerts from {}: {}", d.info.title(), svc.source().label())
                        } else {
                            format!("Alerts: {}", svc.source().label())
                        });
                    }
                }
                let h = self.notifier.health();
                if let Some(e) = h.notify_error {
                    v.push(format!("Desktop notifications unavailable: {e}"));
                }
                if let Some(e) = h.sound_error {
                    v.push(format!("Sound unavailable: {e}"));
                }
                v
            },
            models: match fake_model {
                Some(f) => f.view(),
                None => self.models_view(),
            },
            detected: &self.detected,
            event_clips: self.event_clips.usage(),
            watched: self
                .watch_plan()
                .into_iter()
                .map(|(c, plan)| {
                    // (Its cost is known from the next frame on.)
                    let cost = plan.map(|_| self.watcher.cpu(&c.key).unwrap_or(0.0));
                    (c.name.clone(), cost)
                })
                .collect(),
            watched_elsewhere: {
                let here = |k: &str| self.channels.iter().any(|c| c.key == k);
                let watch = &self.settings.labels.watch;
                watch.iter().filter(|(k, on)| **on && !here(k)).count()
            },
        };
        // The camera picked under Cameras, read when it is first shown.
        let wanted = (self.settings_section == settings_ui::Section::Cameras)
            .then(|| match &self.camera_view.camera {
                Some(k) if cameras.iter().any(|c| c.key == *k) => Some(k.clone()),
                _ => cameras.first().map(|c| c.key.clone()),
            })
            .flatten();
        // The recorder flag may still change right after sign-in.
        let wanted = wanted.map(|k| (self.is_recorder(&k), k));
        let shown = self.camera_settings.as_ref();
        if shown.map(|s| (s.recorder, &s.key)) != wanted.as_ref().map(|(r, k)| (*r, k)) {
            self.camera_settings = wanted.and_then(|(recorder, key)| {
                let source = match &self.channel(&key)?.source {
                    Source::Live(o) => camera_settings::Source::Camera(o.clone()),
                    _ => camera_settings::imaginary(),
                };
                let (rt, repaint) = (self.rt.handle(), self.repaint.clone());
                Some(CameraSettings::open(rt, repaint, key, recorder, source))
            });
        }
        let before = self.settings.clone();
        let action = egui::CentralPanel::default()
            .show(ui, |ui| {
                settings_ui::show(
                    ui,
                    &mut self.settings_section,
                    &mut self.settings,
                    &cx,
                    &mut self.camera_view,
                    self.camera_settings.as_mut(),
                    &mut self.users,
                )
            })
            .inner;
        if self.settings.video.hw_decoding != before.video.hw_decoding {
            // Restart the pipelines with the new decoder choice.
            self.stop_all();
            self.running.clear();
        }
        match action {
            Some(settings_ui::Action::Close) => self.settings_open = false,
            Some(settings_ui::Action::Restart(prefix)) => {
                self.ask_confirm(prefix, Ask::Restart);
            }
            Some(settings_ui::Action::Users(prefix)) => {
                if self.users.get(&prefix).is_some() {
                    self.users.close(ui.ctx(), &prefix);
                } else {
                    self.open_users(&prefix);
                }
            }
            Some(settings_ui::Action::ReadUsers(prefix)) => self.open_users(&prefix),
            Some(settings_ui::Action::DeleteUser(prefix, name)) => {
                self.users.close_form(ui.ctx());
                self.ask_confirm(prefix, Ask::DeleteUser(name));
            }
            Some(settings_ui::Action::SendUserForm) => {
                self.users
                    .send_form(ui.ctx(), self.rt.handle(), &self.repaint);
            }
            Some(settings_ui::Action::ReadStorage(prefix)) => self.storage.forget(&prefix),
            Some(settings_ui::Action::ReadClock(prefix)) => self.clocks.forget(&prefix),
            Some(settings_ui::Action::SetClock(prefix, None)) => self.set_clock(&prefix, false),
            Some(settings_ui::Action::SetClock(prefix, Some(jump))) => {
                self.ask_confirm(prefix, Ask::SetClock(jump));
            }
            Some(settings_ui::Action::ClearEventClips) => {
                self.ask_confirm(String::new(), Ask::ClearEventClips);
            }
            Some(settings_ui::Action::ClearPins) => self.arrangement.pins.clear(),
            Some(settings_ui::Action::Pin(k, Some(p))) => {
                self.arrangement.pins.insert(k, p);
            }
            Some(settings_ui::Action::Pin(k, None)) => {
                self.arrangement.pins.remove(&k);
            }
            // Both ask first; `show_confirm` closes Settings if the sign-in form takes over.
            Some(settings_ui::Action::SignOut(prefix)) => {
                self.side_action(SideAction::SignOut(prefix));
            }
            Some(settings_ui::Action::Remove(prefix)) => {
                self.side_action(SideAction::Remove(prefix));
            }
            Some(settings_ui::Action::SignIn(prefix)) => {
                if let Some(d) = listed.into_iter().find(|d| d.prefix == prefix) {
                    self.side_action(SideAction::SignIn(d.info));
                    // The sign-in window (no saved password) shows over the cameras.
                    if self.login.is_some() {
                        self.settings_open = false;
                    }
                }
            }
            Some(settings_ui::Action::ForgetUnencrypted(prefix)) => {
                self.forget_unencrypted(&prefix);
            }
            Some(settings_ui::Action::Model(op)) => self.model_op(op),
            Some(settings_ui::Action::AddDevice) => {
                self.settings_open = false;
                self.open_add_device(None, None);
            }
            None => {}
        }
    }

    // --- AI-label models: what Settings -> AI labels reads and does ------------------------

    /// Collects a finished model job and keeps repainting while one runs, so progress moves.
    fn model_frame(&mut self, ctx: &egui::Context) {
        self.model.poll();
        if self.model.busy() {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }

    fn models_view(&self) -> settings_ui::ModelsView {
        settings_ui::ModelsView {
            rows: detect::MODELS
                .iter()
                .map(|spec| settings_ui::ModelRow {
                    spec,
                    state: self.model.state(spec),
                })
                .collect(),
            load: self.model.load_status().clone(),
            load_progress: self.model.load_progress(),
            busy: self.model.busy(),
            ms_per_frame: match self.labeler.state() {
                labeler::RunState::Ready { ms_per_frame } => *ms_per_frame,
                _ => None,
            },
        }
    }

    /// The recorder's built-in AI for the camera `key` ("host:port/ch<N>"), as the alert
    /// service of its device read it.
    fn camera_ai(&self, key: &str) -> alerts::AiCaps {
        let Some(d) = self.devices.iter().find(|d| key.starts_with(&d.prefix)) else {
            return alerts::AiCaps::Unknown;
        };
        let channel = key[d.prefix.len()..]
            .strip_prefix("ch")
            .and_then(|n| n.parse::<u8>().ok());
        match (&d.alert_service, channel) {
            (Some(svc), Some(ch)) => alerts::caps_of(&svc.ai_caps(), ch),
            _ => alerts::AiCaps::Unknown,
        }
    }

    fn model_op(&mut self, op: settings_ui::ModelOp) {
        use settings_ui::ModelOp;
        let started = match op {
            ModelOp::Download(spec) => self.model.start_download(spec),
            ModelOp::Cancel => {
                self.model.cancel();
                Ok(())
            }
            ModelOp::Remove(spec) => self.model.remove(spec),
            // Modal native dialog; `None` = the user closed it.
            ModelOp::LoadFile => match model::pick_model_file() {
                Some(path) => self.model.start_load_file(path),
                None => Ok(()),
            },
        };
        if let Err(why) = started {
            log::warn!("AI-label model: {why}");
        }
    }

    /// Start or stop each device's alert service to match the settings.
    fn sync_alert_service(&mut self) {
        if !self.settings.alerts.enabled {
            self.stop_alert_service();
            return;
        }
        for d in &mut self.devices {
            if d.alert_service.is_some() {
                continue;
            }
            let live: Vec<&LiveOpts> = self
                .channels
                .iter()
                .filter(|c| c.key.starts_with(&d.prefix))
                .filter_map(|c| match &c.source {
                    Source::Live(o) => Some(o),
                    _ => None,
                })
                .collect();
            let Some(first) = live.first() else { continue };
            let channels = live.iter().map(|o| o.channel).collect();
            d.alert_service = Some(AlertService::start(
                (*first).clone(),
                channels,
                self.rt.handle(),
                self.repaint.clone(),
            ));
        }
    }

    /// Stop following alerts; whatever was going on is marked as ended now.
    fn stop_alert_service(&mut self) {
        // Apply what already arrived, then end whatever is still going on.
        self.process_alerts();
        for d in &mut self.devices {
            if let Some(svc) = d.alert_service.take() {
                self.alerts.close_open(&d.prefix, svc.now_local());
                self.labeler.forget_device(&d.prefix);
            }
        }
    }

    /// New alert edges: pass them through the label merger (which may hold, drop or add
    /// nvrlink's own labels), then update the list, flash, notify and chime as set up.
    fn process_alerts(&mut self) {
        let mut edges = Vec::new();
        for d in &self.devices {
            if let Some(svc) = &d.alert_service {
                edges.extend(svc.drain().into_iter().map(|e| (d.prefix.clone(), e)));
            }
        }
        self.inject_fake_edge(&mut edges);
        let now = crate::clock::now_display();
        let mut actions = self.labeler.poll();
        let judged = self.labeler.take_evidence();
        for e in &judged {
            self.evidence.record(e.clone());
        }
        self.just_judged = judged_by_event(judged);
        for (prefix, e) in edges {
            let key = format!("{prefix}ch{}", e.channel);
            if !self.channels.iter().any(|c| c.key == key) {
                continue;
            }
            let mode = self.label_mode(&prefix, &key, e.channel);
            actions.extend(self.labeler.on_edge(&key, mode, &e, now));
        }
        for m in self.watcher.poll() {
            let Some(mode) = self.mode_of_key(&m.key) else {
                continue;
            };
            let Some(channel) = m.key.rsplit_once("ch").and_then(|(_, n)| n.parse().ok()) else {
                continue;
            };
            actions.extend(self.labeler.on_watch(&m.key, channel, mode, m.active, now));
        }
        if self.label_tick.elapsed() >= Duration::from_millis(500) {
            self.label_tick = Instant::now();
            actions.extend(self.labeler.tick(now));
        }
        self.apply_label_actions(actions);
        self.flash.retain(|_, (_, until)| Instant::now() < *until);
    }

    /// An alert edge that came through the merger: update the list, then flash, notify and
    /// chime as set up.
    fn apply_edge(&mut self, key: &str, e: &alerts::Edge) {
        let Some(ch) = self.channels.iter().find(|c| c.key == key) else {
            return;
        };
        let s = &self.settings.alerts;
        let Some(alert) = self.alerts.apply(&ch.key, &ch.name, e, s) else {
            return;
        };
        // An alert nvrlink had a say in shows what its check saw. A camera-only alert has
        // none, even when a check of an earlier event is still in `just_judged`.
        if alert.origin != alerts::Origin::Camera
            && let Some(ev) = self.just_judged.get(key)
        {
            self.evidence.attach(alert.id, ev.clone());
        }
        if s.highlight {
            self.flash.insert(
                alert.key.clone(),
                (alert.kind, Instant::now() + Duration::from_secs(10)),
            );
        }
        if s.notify {
            let at = crate::clock::hms(alert.start);
            let body = match alert.origin {
                alerts::Origin::Camera => format!("Detected at {at}"),
                alerts::Origin::Nvrlink => format!("Detected by nvrlink at {at}"),
                alerts::Origin::Both => format!("Detected at {at}, checked by nvrlink"),
            };
            self.notifier
                .notify(format!("{} · {}", alert.kind.label(), alert.camera), body);
        }
        if s.sound {
            self.notifier.chime(s.volume);
        }
    }

    /// Alert sources that aren't live pushes ("polling", "connecting…"), per device.
    fn alert_sources(&self) -> Vec<String> {
        self.devices
            .iter()
            .filter_map(|d| {
                let svc = d.alert_service.as_ref()?;
                (svc.source() != alerts::Source::Push).then(|| {
                    if self.devices.len() > 1 {
                        format!("{}: {}", d.info.title(), svc.source().label())
                    } else {
                        format!("Alerts: {}", svc.source().label())
                    }
                })
            })
            .collect()
    }

    /// The live alert list (right panel). Click an alert to watch it in playback.
    fn alert_list(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.strong("Alerts");
            if !self.alerts.list().is_empty()
                && ui
                    .small_button("Clear")
                    .on_hover_text("Clear the list")
                    .clicked()
            {
                self.alerts.clear();
            }
        });
        ui.add_space(4.0);
        let s = &self.settings.alerts;
        if !s.enabled {
            ui.weak("Alerts are off. Turn them on in Settings under Alerts.");
            return;
        }
        if !s.list {
            ui.weak("The alert list is off. Turn it on in Settings under Alerts.");
            return;
        }
        for line in self.alert_sources() {
            ui.weak(line);
        }
        if self.alerts.list().is_empty() {
            ui.weak("Nothing detected since nvrlink started.");
            return;
        }
        ui.weak("Click an alert to watch it.");
        ui.separator();
        let mut open = None;
        let mut enlarge = None;
        let items: Vec<alerts::Alert> = self.alerts.list().to_vec();
        let ctx = ui.ctx().clone();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_viewport(ui, |ui, view| {
                // Rows differ in height (a picture makes a row taller), so only the rows
                // in view are drawn and the others just take their space.
                let mut y = 0.0;
                for a in &items {
                    let evidence = self
                        .evidence
                        .for_alert(a.id)
                        .filter(|e| e.picture.is_some());
                    let row_h = if evidence.is_some() {
                        ALERT_ROW_PIC_H
                    } else {
                        ALERT_ROW_H
                    };
                    if y + row_h < view.min.y || y > view.max.y {
                        ui.add_space(row_h + ui.spacing().item_spacing.y);
                        y += row_h + ui.spacing().item_spacing.y;
                        continue;
                    }
                    y += row_h + ui.spacing().item_spacing.y;
                    let (rect, resp) =
                        ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::click());
                    let left = if evidence.is_some() {
                        THUMB_PAD + crate::evidence_ui::THUMB_W + 8.0
                    } else {
                        16.0
                    };
                    let p = ui.painter();
                    if resp.hovered() {
                        p.rect_filled(rect, 4.0, Color32::from_white_alpha(12));
                    } else if !a.seen {
                        p.rect_filled(rect, 4.0, ACCENT.gamma_multiply(0.18));
                    }
                    p.rect_filled(
                        Rect::from_min_size(rect.min + vec2(4.0, 6.0), vec2(4.0, row_h - 12.0)),
                        2.0,
                        a.kind.color(),
                    );
                    p.text(
                        rect.min + vec2(left, 4.0),
                        Align2::LEFT_TOP,
                        format!("{}  {}", crate::clock::hms(a.start), a.kind.label()),
                        FontId::proportional(13.0),
                        Color32::from_gray(225),
                    );
                    let how_long = match a.end {
                        None => "now".to_owned(),
                        Some(e) => format!("{} s", (e - a.start).max(1)),
                    };
                    p.text(
                        rect.min + vec2(left, 20.0),
                        Align2::LEFT_TOP,
                        format!("{} · {how_long}", a.camera),
                        FontId::proportional(11.5),
                        Color32::from_gray(150),
                    );
                    if a.origin != alerts::Origin::Camera {
                        // With a picture the row has room for the tag on its own line.
                        let tag_row = if evidence.is_some() {
                            rect.translate(vec2(0.0, row_h - 22.0))
                        } else {
                            rect
                        };
                        nvrlink_tag(ui, tag_row, a.origin);
                    }
                    let mut thumb_clicked = false;
                    if let Some(ev) = evidence
                        && let Some(pic) = &ev.picture
                    {
                        let thumb = Rect::from_min_size(
                            rect.min
                                + vec2(
                                    THUMB_PAD + 6.0,
                                    (row_h - crate::evidence_ui::THUMB_H) / 2.0,
                                ),
                            vec2(crate::evidence_ui::THUMB_W, crate::evidence_ui::THUMB_H),
                        );
                        if self.thumbs.get(&a.id).is_none() {
                            let tex = crate::evidence_ui::thumbnail_of(&ctx, "thumb", pic);
                            self.thumbs.insert(a.id, tex);
                        }
                        if let Some(tex) = self.thumbs.peek(&a.id) {
                            crate::evidence_ui::paint_thumb(ui.painter(), tex, ev, thumb);
                        }
                        let t = ui
                            .interact(
                                thumb,
                                ui.make_persistent_id(("thumb", a.id)),
                                Sense::click(),
                            )
                            .on_hover_cursor(CursorIcon::ZoomIn)
                            .on_hover_text("Enlarge");
                        thumb_clicked = t.clicked();
                        if thumb_clicked {
                            enlarge = Some((a.camera.clone(), ev.clone()));
                        }
                    }
                    if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() && !thumb_clicked {
                        open = Some(a.clone());
                    }
                }
            });
        if let Some((camera, ev)) = enlarge {
            self.detail = crate::evidence_ui::Detail::new(&ctx, camera, ev);
        }
        if let Some(a) = open {
            self.open_alert(&a);
        }
    }

    /// Watch an alert: show its camera, switch to playback, start just before it.
    fn open_alert(&mut self, a: &alerts::Alert) {
        // Playback has its own layout: switch first, then show the camera alone.
        self.enter_playback_at(Some(a.start - 5));
        self.arrangement.focus_on(&a.key);
    }

    fn stop_all(&mut self) {
        self.labeler.cancel_all();
        for r in self.running.values() {
            r.tile.stop();
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline && !self.running.values().all(|r| r.tile.decoder_done()) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// `--screenshot`: grab the window once the time is up, then close.
    fn maybe_screenshot(&mut self, ctx: &egui::Context) {
        // The picture is read back when a later frame is painted, and a hidden window paints
        // none unless asked.
        if self.screenshot.as_ref().is_some_and(|s| s.requested) {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
        }
        // An idle window doesn't redraw by itself: wake it when the time comes.
        if let Some(s) = &self.screenshot
            && !s.requested
        {
            ctx.request_repaint_after(s.at.saturating_duration_since(Instant::now()));
        }
        if let Some(s) = &mut self.screenshot
            && !s.requested
            && Instant::now() >= s.at
        {
            s.requested = true;
            let path = s.path.clone();
            let c = ctx.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                egui::ScreenshotCallback::new(move |img| {
                    match save_ppm(&path, &img) {
                        Ok(()) => eprintln!("screenshot saved to {}", path.display()),
                        Err(e) => eprintln!("screenshot failed: {e}"),
                    }
                    c.send_viewport_cmd(egui::ViewportCommand::Close);
                }),
            ));
        }
    }

    fn drag_point(&self, p: DragPoint) -> Option<egui::Pos2> {
        match p {
            DragPoint::Slot(n) => self
                .slot_rects
                .iter()
                .find(|(s, _)| *s == n)
                .map(|(_, r)| r.center()),
            DragPoint::Camera(i) => self.sidebar_rows.get(i).map(|r| r.center()),
            DragPoint::Bell(i) => self.sidebar_rows.get(i).map(|r| bell_rect(*r).center()),
            DragPoint::Sidebar => self
                .sidebar_rect
                .map(|r| r.center_bottom() - vec2(0.0, 60.0)),
        }
    }

    fn channel(&self, key: &str) -> Option<&Channel> {
        self.channels.iter().find(|c| c.key == key)
    }

    /// Cameras on the current page, as (key, name).
    fn visible_rows(&self) -> Vec<(ChannelKey, String)> {
        self.arrangement
            .visible()
            .into_iter()
            .flatten()
            .filter_map(|k| self.channel(&k).map(|c| (k.clone(), c.name.clone())))
            .collect()
    }

    fn status(&self, key: &str) -> Option<TileStatus> {
        self.running.get(key).map(|r| r.tile.status())
    }

    fn enter_playback(&mut self) {
        self.enter_playback_at(None);
    }

    /// Switch to playback, at device-local time `at` or where playback was left.
    fn enter_playback_at(&mut self, at: Option<i64>) {
        if !self.playback_on {
            self.arrangement.enter_playback();
        }
        self.playback_on = true;
        if self.playback.is_none() {
            let cams = self.cameras();
            log::info!("playback: opening ({} cameras)", cams.len());
            self.playback = Some(Playback::new(&cams, self.rt.handle(), self.repaint.clone()));
        }
        let Some(pb) = &mut self.playback else { return };
        match at {
            Some(t) => pb.open_at(t),
            // Resume where we left off, with fresh pipelines (unless the start is still
            // being chosen: that carries on by itself).
            None if pb.ready() => pb.resume(),
            None => {}
        }
        // After the open/resume above, which would otherwise cover the timeline with
        // "Loading…" while a seek settles. File clips only: a real device is not seeded.
        if fake::playback_requested() {
            let files_only = !self.channels.is_empty() && self.channels.iter().all(|c| c.is_file());
            if files_only {
                let keys: Vec<_> = self.channels.iter().map(|c| c.key.clone()).collect();
                if let Some(pb) = &mut self.playback {
                    pb.seed_demo(&keys, fake::playback_events_only());
                }
            } else {
                log::warn!("NVRLINK_FAKE_PLAYBACK works with --file test clips only; ignored");
            }
        }
    }

    /// Live cameras, for the playback queries.
    fn cameras(&self) -> playback::Cameras {
        self.channels
            .iter()
            .filter_map(|c| match &c.source {
                Source::Live(o) => Some((c.key.clone(), o.clone())),
                _ => None,
            })
            .collect()
    }

    /// Texture id and pipeline key for a camera in the current mode.
    /// The stream a camera plays now: `--stream`, else its pin, else the resolution
    /// setting applied to the size of its tile on the current page.
    fn stream_for(&self, key: &str) -> StreamKind {
        if let Some(s) = self.stream_override {
            return s;
        }
        let big = self
            .arrangement
            .visible()
            .iter()
            .position(|k| k.as_deref() == Some(key))
            .is_some_and(|i| {
                self.arrangement
                    .preset()
                    .big_cells()
                    .get(i)
                    .copied()
                    .unwrap_or(false)
            });
        // Faster than 1x, Auto plays SD: the recorder can't send a 4K stream several
        // times faster than real time, and the tile would fall behind the others.
        let fast = self.playback_on && self.playback.as_ref().is_some_and(|p| p.speed > 1);
        pick_stream(
            self.settings.video.resolution,
            self.arrangement.pins.get(key).copied(),
            big && !fast,
        )
    }

    /// Texture id and pipeline key of a camera's current pipeline. The key carries the
    /// stream (`#hd` / `#sd`) and, in playback, the generation (`@n`).
    fn run_ref(&self, ch: &Channel) -> (u64, String) {
        let tag = match ch.source {
            Source::Live(_) => match self.stream_for(&ch.key) {
                StreamKind::Main => "#hd",
                _ => "#sd",
            },
            _ => "",
        };
        if let Some(generation) = self.sample_pick_of(ch).map(|p| p.0) {
            return (ch.id, format!("{}@{generation}", ch.key));
        }
        match (&self.playback, self.playback_on, &ch.source) {
            (Some(pb), true, Source::Live(_)) => (
                ch.id + playback::ID_BASE,
                format!("{}{tag}@{}", ch.key, pb.generation),
            ),
            _ => (ch.id, format!("{}{tag}", ch.key)),
        }
    }

    /// The picked event to play from disk on a test clip's tile.
    fn sample_pick_of(&self, ch: &Channel) -> Option<&(u64, ChannelKey, crate::event_clips::Pick)> {
        let now = self.playback.as_ref().filter(|_| self.playback_on)?;
        let p = self.sample_pick.as_ref()?;
        (p.0 == now.generation && p.1 == ch.key).then_some(p)
    }

    /// Test clips: look once for each playback run whether the picked event is on disk. (Their
    /// tiles have no run of their own otherwise.)
    fn sync_sample_pick(&mut self) {
        let Some(pb) = self.playback.as_ref().filter(|_| self.playback_on) else {
            (self.sample_pick, self.sample_seen) = (None, None);
            return;
        };
        if self.sample_seen.replace(pb.generation) == Some(pb.generation) {
            return;
        }
        let id = pb.picked().filter(|id| {
            self.channel(&id.0)
                .is_some_and(|c| matches!(c.source, Source::File { .. }))
        });
        self.sample_pick = id.and_then(|id| {
            let pick = self.event_clips.pick(&id, StreamKind::Main, pb.speed)?;
            Some((pb.generation, id.0, pick))
        });
    }

    /// The running pipeline of the camera to be heard: the selected one, while sound is
    /// on.
    fn sound_tile(&self) -> Option<Arc<Tile>> {
        if !self.settings.sound.on {
            return None;
        }
        let ch = self.channel(self.arrangement.selected()?)?;
        let run = self.run_ref(ch).1;
        self.running.get(&run).map(|r| r.tile.clone())
    }

    /// Point the sound output at the camera to be heard (another camera, a new pipeline
    /// after a seek or quality change, or none).
    fn sync_sound(&mut self) {
        let audio = self.notifier.audio();
        audio.set_volume(self.settings.sound.volume);
        let want = self.sound_tile();
        let same = match (&want, &self.heard) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        if let Some(old) = self.heard.take() {
            old.set_audio(None);
        }
        match &want {
            Some(t) => {
                let feed = audio.feed();
                // No sound output: try again next frame rather than counting it heard.
                if feed.is_none() {
                    return;
                }
                t.set_audio(feed);
            }
            None => audio.silence(),
        }
        self.heard = want;
    }

    /// Turn camera sound on or off. On with nothing selected selects the first camera on
    /// screen, so the outline always shows which one is heard.
    fn toggle_sound(&mut self) {
        self.settings.sound.on = !self.settings.sound.on;
        if self.settings.sound.on && self.arrangement.selected().is_none() {
            let first = self.arrangement.visible().into_iter().flatten().next();
            if let Some(k) = first {
                self.arrangement.select(&k);
            }
        }
    }

    /// The camera a clip is saved from: `key`, else the selected camera, else the only one
    /// on screen. Its connection details and name.
    fn clip_target(&self, key: Option<&str>) -> Option<(LiveOpts, String)> {
        let visible = self.visible_rows();
        let key = key
            .map(str::to_owned)
            .or_else(|| self.arrangement.selected().map(str::to_owned))
            .or_else(|| (visible.len() == 1).then(|| visible[0].0.clone()))?;
        let ch = self.channel(&key)?;
        match &ch.source {
            Source::Live(o) => Some((o.clone(), ch.name.clone())),
            _ => None,
        }
    }

    /// Start saving a clip of `key` (None: see `clip_target`).
    fn save_clip(&mut self, key: Option<&str>, span: crate::clips::Span) {
        let Some((opts, name)) = self.clip_target(key) else {
            if let Some(pb) = &mut self.playback {
                pb.notice = Some("Select a camera to save a clip of it".into());
            }
            return;
        };
        self.event_clips.step_aside();
        self.clips
            .start(self.rt.handle(), self.repaint.clone(), opts, name, span);
    }

    /// Save the picture of the camera shown alone, on a background thread (a 4K PNG
    /// takes a moment).
    fn take_snapshot(&mut self) {
        let Some((name, frame, pos)) = self.focus_frame.clone() else {
            return;
        };
        // The moment in the recording, else now (display time, like the timeline).
        let when = pos.unwrap_or_else(crate::clock::now_display);
        let dir = crate::snapshot::pictures_dir().join("nvrlink");
        let result = Arc::new(std::sync::Mutex::new(None));
        let out = result.clone();
        let repaint = self.repaint.clone();
        std::thread::spawn(move || {
            let path = crate::snapshot::unique_path(&dir, &crate::snapshot::file_name(&name, when));
            let r = crate::snapshot::save(&frame, &path)
                .map(|()| path)
                .map_err(|e| format!("{e:#}"));
            if let Err(e) = &r {
                log::warn!("snapshot: {e}");
            }
            *out.lock().unwrap() = Some(r);
            repaint();
        });
        self.snapshot = Some(SnapshotNotice {
            result,
            shown_until: Instant::now() + Duration::from_secs(8),
        });
    }

    /// "Snapshot saved" with a button to show the file, for a few seconds.
    fn snapshot_notice(&mut self, ui: &mut egui::Ui) {
        let Some(n) = &self.snapshot else { return };
        if Instant::now() > n.shown_until {
            self.snapshot = None;
            return;
        }
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        ui.separator();
        match &*n.result.lock().unwrap() {
            None => {
                ui.weak("Saving snapshot…");
            }
            Some(Ok(path)) => {
                ui.label("Snapshot saved")
                    .on_hover_text(path.display().to_string());
                if ui.small_button("Show").clicked() {
                    crate::snapshot::reveal(path);
                }
            }
            Some(Err(e)) => {
                ui.colored_label(ERROR_TEXT, "Snapshot failed")
                    .on_hover_text(e);
            }
        }
    }

    /// Scroll to zoom and drag to move, on the camera shown alone (`resp` is its tile,
    /// `video` where its picture is drawn).
    fn zoom_input(&mut self, ui: &egui::Ui, resp: &egui::Response, video: Rect) {
        let at = |p: egui::Pos2| {
            [
                ((p.x - video.min.x) / video.width()).clamp(0.0, 1.0),
                ((p.y - video.min.y) / video.height()).clamp(0.0, 1.0),
            ]
        };
        if let Some(p) = resp.hover_pos() {
            // Mouse wheel / two-finger scroll, and trackpad pinch.
            let (scroll, pinch) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
            let factor = pinch * (scroll * 0.0025).exp();
            if (factor - 1.0).abs() > 1e-4 {
                self.zoom.zoom_at(factor, at(p));
            }
        }
        if self.zoom.is_zoomed() {
            if resp.dragged() {
                let d = resp.drag_delta();
                self.zoom.pan([d.x / video.width(), d.y / video.height()]);
            }
            if resp.hovered() {
                ui.ctx().set_cursor_icon(if resp.dragged() {
                    CursorIcon::Grabbing
                } else {
                    CursorIcon::Grab
                });
            }
        }
    }

    /// Keep the clips of the events listed in playback on this computer, when that is on and
    /// the recorder has nothing else to do. Runs in every pass, drawn or not.
    fn sync_event_clips(&mut self) {
        for d in &self.devices {
            // Its recordings since then can have times that older footage has too.
            if d.guard.take_clock_set() {
                self.event_clips.forget_device(&d.prefix);
            }
        }
        // Removed, here or in the sign-in form, or pushed off the end of the list.
        let listed = self.known.iter().map(|k| device_prefix(&k.host, k.port));
        self.event_clips.follow_devices(listed.collect());
        let s = &self.settings.event_clips;
        self.event_clips.configure(s.on, s.size_gb);
        if self.event_clips.plan_due() && self.playback_on {
            let wants = self.wanted_clips();
            let here = self.event_clips.plan(wants);
            if let Some(pb) = &mut self.playback {
                pb.on_disk = here;
            }
        }
        if !s.on
            && let Some(pb) = &mut self.playback
        {
            pb.on_disk.clear();
        }
        let pb = self.playback.as_ref().filter(|_| self.playback_on);
        let mut busy = crate::event_clips::Busy {
            away: pb.is_none_or(|pb| !pb.ready() || pb.busy()),
            starting: pb.is_some_and(Playback::is_seeking),
            saving: self.clips.busy(),
            playing: 0,
            fast: pb.is_some_and(|pb| pb.speed > 1),
        };
        for (_, r) in self.running.iter().filter(|(k, _)| k.contains('@')) {
            let st = r.tile.status();
            match st.state.as_str() {
                _ if st.error.is_some() => busy.starting = true,
                "playing" if st.from_disk => {}
                "playing" => busy.playing += 1,
                "no footage at this time" | "no more recordings" | "no camera on this channel" => {}
                _ => busy.starting = true,
            }
        }
        self.event_clips.allow(busy);
    }

    /// The events listed now whose clips to keep, those nearest the playhead first.
    fn wanted_clips(&self) -> Vec<crate::event_clips::Want> {
        use crate::event_clips::{Source as From, Want};
        let Some(pb) = &self.playback else {
            return Vec::new();
        };
        // (A Moment's cameras too, when one of them is shown alone.)
        let rows = pb.listed_rows(&self.visible_rows());
        let (now, pos) = (crate::clock::now_display(), pb.position());
        let mut items = pb.items(&rows);
        items.sort_by_key(|i| (i.start - pos).abs());
        let recordings: HashMap<&str, Vec<(i64, i64)>> = rows
            .iter()
            .map(|(k, _)| (k.as_str(), pb.listed_recordings(k)))
            .collect();
        let want = |i: playback::Item| {
            let source = match &self.channel(&i.key)?.source {
                Source::File { es, index, codec } => From::Sample {
                    es: es.clone(),
                    index: index.clone(),
                    codec: *codec,
                },
                Source::Live(o) | Source::Replay(ReplayOpts { live: o, .. }) => {
                    From::Recorder(o.clone())
                }
            };
            // As the camera plays when it is shown alone.
            let stream = self.stream_override.unwrap_or_else(|| {
                let pin = self.arrangement.pins.get(&i.key).copied();
                pick_stream(self.settings.video.resolution, pin, true)
            });
            let recordings = recordings.get(i.key.as_str())?;
            let id = (i.key, i.start, i.end);
            Want::new(id, recordings, source, stream, now)
        };
        items.into_iter().filter_map(want).collect()
    }

    fn status_of(&self, ch: &Channel) -> Option<TileStatus> {
        self.status(&self.run_ref(ch).1)
    }

    /// Start pipelines for visible cameras; stop those hidden for longer than the grace
    /// period (playback pipelines stop at once: a new one replaces them on every seek).
    fn sync_pipelines(&mut self, visible: &HashSet<ChannelKey>) {
        let now = Instant::now();
        self.sync_sample_pick();
        let paused = self.playback_on && self.playback.as_ref().is_some_and(|p| p.paused);
        // Pipeline key → (texture id, name, source) for what should be running.
        let mut wanted: HashMap<String, (u64, String, Source)> = HashMap::new();
        let mut keep_ids: HashSet<u64> = HashSet::new();
        for ch in self.channels.iter().filter(|c| visible.contains(&c.key)) {
            let (id, key) = self.run_ref(ch);
            keep_ids.insert(id);
            let stream = self.stream_for(&ch.key);
            let source = match (&ch.source, &self.playback, self.playback_on) {
                (Source::Live(o), Some(pb), true) => {
                    // Paused: keep the last picture, run nothing. Not ready: the start
                    // position isn't chosen yet.
                    if paused || !pb.ready() {
                        continue;
                    }
                    Source::Replay(ReplayOpts {
                        live: LiveOpts {
                            stream,
                            ..o.clone()
                        },
                        // From where playback is now, not where it was last sought:
                        // pipelines also start mid-play (leaving the single view, a
                        // page change, an HD/SD switch).
                        from: pb.position(),
                        speed: pb.speed,
                        clock: pb.clock.clone(),
                        disk: pb
                            .picked()
                            .filter(|id| id.0 == ch.key)
                            .and_then(|id| self.event_clips.pick(&id, stream, pb.speed)),
                    })
                }
                (Source::File { .. }, Some(pb), true) if self.sample_pick_of(ch).is_some() => {
                    if paused {
                        continue;
                    }
                    Source::Replay(ReplayOpts {
                        live: pipeline::no_recorder(),
                        from: pb.position(),
                        speed: pb.speed,
                        clock: pb.clock.clone(),
                        disk: self.sample_pick_of(ch).map(|p| p.2.clone()),
                    })
                }
                (Source::Live(o), _, _) => Source::Live(LiveOpts {
                    stream,
                    ..o.clone()
                }),
                (src, _, _) => src.clone(),
            };
            wanted.insert(key, (id, ch.name.clone(), source));
        }
        for (key, (id, name, source)) in &wanted {
            if let Some(r) = self.running.get_mut(key) {
                r.hidden_since = None;
            } else {
                log::debug!("starting pipeline {key}");
                self.event_clips.step_aside();
                let tile = Tile::new(*id, name.clone());
                pipeline::spawn(
                    tile.clone(),
                    source.clone(),
                    self.hw_mode(),
                    self.repaint.clone(),
                    self.rt.handle(),
                );
                self.running.insert(
                    key.clone(),
                    Running {
                        tile,
                        hidden_since: None,
                    },
                );
            }
        }
        // A camera that switched stream (SD ↔ HD): once the new stream shows a picture,
        // the old one can go at once instead of after the grace period.
        let base = |k: &str| k.split(['#', '@']).next().unwrap_or("").to_owned();
        let replaced: HashSet<String> = wanted
            .keys()
            .filter(|k| !k.contains('@'))
            .filter(|k| {
                self.running
                    .get(*k)
                    .is_some_and(|r| r.tile.status().res.is_some())
            })
            .map(|k| base(k))
            .collect();
        let mut stopped = false;
        self.running.retain(|key, r| {
            if wanted.contains_key(key) {
                return true;
            }
            let since = *r.hidden_since.get_or_insert(now);
            if !key.contains('@') && !replaced.contains(&base(key)) && now - since < HIDDEN_GRACE {
                return true;
            }
            log::debug!("stopping pipeline {key}");
            r.tile.stop();
            stopped = true;
            false
        });
        if stopped {
            // Free textures of cameras that are gone, but keep the ones still on screen
            // (a paused or restarting playback tile keeps showing its last picture).
            let alive: HashSet<u64> = self
                .running
                .values()
                .map(|r| r.tile.id)
                .chain(keep_ids)
                .collect();
            self.has_video.retain(|id| alive.contains(id));
            if let Some(r) = self
                .render_state
                .renderer
                .write()
                .callback_resources
                .get_mut::<VideoRenderer>()
            {
                r.retain(|id| alive.contains(&id));
            }
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            // While Settings covers the grid, the Cameras and bell toggles read as off and
            // a click on either goes back to the cameras with that panel shown.
            let on_grid = !self.settings_open;
            if ui
                .selectable_label(self.sidebar && on_grid, "☰ Cameras")
                .on_hover_text("Show or hide the camera list")
                .clicked()
            {
                self.sidebar = !(self.sidebar && on_grid);
                self.settings_open = false;
            }
            // Layouts and pages act on the grid, so they hide while Settings covers it.
            if !self.settings_open {
                ui.separator();
                let focused = self.arrangement.is_focused();
                for p in PRESETS {
                    let on = !focused && self.arrangement.preset == p.id;
                    if preset_button(ui, p, on).clicked() {
                        self.arrangement.set_preset(p.id);
                    }
                }
                let pages = self.arrangement.page_count();
                if pages > 1 {
                    ui.separator();
                    if ui.button("‹").on_hover_text("Previous page (←)").clicked() {
                        self.arrangement.prev_page();
                    }
                    ui.label(format!("{} / {pages}", self.arrangement.page + 1));
                    if ui.button("›").on_hover_text("Next page (→)").clicked() {
                        self.arrangement.next_page();
                    }
                }
                if focused {
                    ui.separator();
                    if ui
                        .button("‹ Back to grid")
                        .on_hover_text("Show all the cameras again (Esc)")
                        .clicked()
                    {
                        self.arrangement.unfocus();
                    }
                    if ui
                        .add_enabled(self.focus_frame.is_some(), egui::Button::new("Snapshot"))
                        .on_hover_text("Save this picture at full resolution to Pictures/nvrlink")
                        .clicked()
                    {
                        self.take_snapshot();
                    }
                    if self.zoom.is_zoomed() {
                        if ui
                            .button(format!("{:.1}× · Reset", self.zoom.scale))
                            .on_hover_text("Show the whole picture (scroll to zoom, drag to move)")
                            .clicked()
                        {
                            self.zoom = Default::default();
                        }
                    } else {
                        ui.weak("Scroll to zoom");
                    }
                    self.ptz_toolbar(ui);
                    self.lens_toolbar(ui);
                    self.siren_toolbar(ui);
                    if let Some(t) = &self.talk {
                        t.notice(ui);
                    }
                }
                // Live: save the last moments of the selected camera.
                if !self.playback_on && self.clip_target(None).is_some() {
                    ui.separator();
                    ui.menu_button("Save clip ▾", |ui| {
                        for (label, secs) in
                            [("Last 30 s", 30), ("Last 2 min", 120), ("Last 5 min", 300)]
                        {
                            if ui
                                .button(label)
                                .on_hover_text(
                                    "Download it from the recorder in HD and save it as an MP4",
                                )
                                .clicked()
                            {
                                self.save_clip(None, crate::clips::Clips::last(secs));
                                ui.close();
                            }
                        }
                    })
                    .response
                    .on_hover_text(format!(
                        "Save the last moments of the selected camera to {}",
                        crate::fetch::clips_dir().display()
                    ));
                }
                self.snapshot_notice(ui);
                self.clips.notice(ui);
            }
            if self
                .channels
                .iter()
                .any(|c| matches!(c.source, Source::Live(_)))
            {
                ui.separator();
                if ui
                    .selectable_label(!self.playback_on, "● Live")
                    .on_hover_text("Live view")
                    .clicked()
                {
                    if self.playback_on {
                        self.arrangement.leave_playback();
                    }
                    self.playback_on = false;
                }
                if ui
                    .selectable_label(self.playback_on, "⟲ Playback")
                    .on_hover_text("Play back recordings")
                    .clicked()
                    && !self.playback_on
                {
                    self.enter_playback();
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if icon_button(ui, Icon::Gear, self.settings_open, 0)
                    .on_hover_text("Settings")
                    .clicked()
                {
                    self.settings_open = !self.settings_open;
                }
                let unseen = if self.settings.alerts.list {
                    self.alerts.unseen()
                } else {
                    0
                };
                if icon_button(ui, Icon::Bell, self.panel_open && on_grid, unseen)
                    .on_hover_text(if self.playback_on {
                        "Event list"
                    } else {
                        "Alerts"
                    })
                    .clicked()
                {
                    self.panel_open = !(self.panel_open && on_grid);
                    self.settings_open = false;
                }
                // Camera sound: the button, and its volume while on.
                if self.settings.sound.on {
                    ui.add_sized(
                        vec2(70.0, 18.0),
                        egui::Slider::new(&mut self.settings.sound.volume, 0.0..=1.0)
                            .show_value(false),
                    )
                    .on_hover_text("Volume");
                }
                let heard = self.sound_tile();
                let tip = match (&heard, self.settings.sound.on) {
                    (_, false) => "Sound off: click to hear the selected camera".to_owned(),
                    (None, true) => "Sound on: select a camera to hear it".to_owned(),
                    (Some(t), true) if t.has_audio() => format!("Hearing {}", t.name),
                    (Some(t), true) => format!("Hearing {} (no audio from it yet)", t.name),
                };
                if icon_button(
                    ui,
                    Icon::Speaker(self.settings.sound.on),
                    self.settings.sound.on,
                    0,
                )
                .on_hover_text(tip)
                .clicked()
                {
                    self.toggle_sound();
                }
                if on_grid || !self.bandwidth.last.is_empty() {
                    ui.separator();
                }
                // The count describes the grid, so it hides with it.
                if on_grid {
                    let playing = self
                        .visible_rows()
                        .iter()
                        .filter_map(|(k, _)| self.channel(k))
                        .filter(|c| self.status_of(c).is_some_and(|s| s.res.is_some()))
                        .count();
                    let shown = self.visible_rows().len();
                    let total = self.channels.len();
                    ui.label(format!(
                        "{playing}/{shown} {} playing",
                        if shown == 1 { "camera" } else { "cameras" }
                    ))
                    .on_hover_text(format!(
                        "Cameras on screen showing video / cameras on screen ({total} in all)"
                    ));
                }
                if !self.bandwidth.last.is_empty() {
                    if on_grid {
                        ui.separator();
                    }
                    ui.monospace(format!("↓ {}", bitrate(self.bandwidth.total)))
                        .on_hover_text("Incoming video and audio from the recorder, all streams");
                }
                if let Some(e) = &self.keychain_error {
                    ui.separator();
                    if ui.small_button("×").on_hover_text("Dismiss").clicked() {
                        self.keychain_error = None;
                    } else {
                        ui.colored_label(Color32::from_rgb(255, 200, 120), "⚠ Password not saved")
                            .on_hover_text(e);
                    }
                }
            });
        });
    }

    /// PTZ follows the selected live camera (blue outline, or shown alone): started when
    /// one is selected, stopped (and any move stopped) otherwise.
    fn sync_ptz(&mut self) {
        // Hide: the camera isn't even asked.
        let want = self
            .control_target()
            .map(|(k, o)| (k, crate::guard::Source::Camera(o)))
            .or_else(|| {
                let k = self.arrangement.selected().filter(|_| !self.playback_on)?;
                let clip = self.channel(k).is_some_and(Channel::is_file);
                Some((k.to_owned(), clip.then(crate::guard::fake).flatten()?))
            })
            .filter(|(k, _)| self.settings.controls.ptz_for(k) != ControlMode::Hide);
        // The recorder flag is in the match too: right after sign-in the channel count may
        // not be known yet, and the camera is asked again once it is.
        let want = want.map(|(k, o)| {
            let recorder = self.is_recorder(&k);
            (k, o, recorder)
        });
        match (want, &self.ptz) {
            (Some((k, _, recorder)), Some(p)) if p.key == k && p.recorder == recorder => {}
            (Some((k, o, recorder)), _) => {
                // Asked again (possibly under other rules): the old answer may not apply.
                if let Some(d) = self.detected.get_mut(&k) {
                    d.ptz = None;
                }
                self.ptz = Some(crate::ptz::Ptz::start(
                    self.rt.handle(),
                    self.repaint.clone(),
                    k,
                    o,
                    recorder,
                ));
            }
            (None, _) => self.ptz = None,
        }
        if let Some(p) = &self.ptz
            && let Some(d) = p.detected()
        {
            self.detected.entry(p.key.clone()).or_default().ptz = Some(d);
        }
        // Like the siren's, its questions are withdrawn outside the single view.
        if (self.settings_open || !self.arrangement.is_focused())
            && let Some(p) = &mut self.ptz
        {
            p.answer(false);
        }
    }

    /// The camera belongs to a recorder (an NVR with several channels), where the ability
    /// info must name the channel. An unknown count (0) is taken as a single camera.
    fn is_recorder(&self, key: &str) -> bool {
        self.devices
            .iter()
            .find(|d| key.starts_with(&d.prefix))
            .is_some_and(|d| d.info.channel_count > 1)
    }

    /// The camera PTZ and talk act on: the selected one (clicked last, or shown alone),
    /// while it's live (not in playback).
    fn control_target(&self) -> Option<(ChannelKey, LiveOpts)> {
        if self.playback_on {
            return None;
        }
        let k = self.arrangement.selected()?.to_owned();
        match &self.channel(&k)?.source {
            Source::Live(o) => Some((k, o.clone())),
            _ => None,
        }
    }

    /// Zoom and focus follow the selected live camera, like PTZ.
    fn sync_lens(&mut self) {
        let want = self.control_target();
        let want = want
            .map(|(k, o)| (k, crate::lens::Source::Camera(o)))
            .or_else(|| {
                let k = self.arrangement.selected().filter(|_| !self.playback_on)?;
                let clip = self.channel(k).is_some_and(Channel::is_file);
                Some((k.to_owned(), clip.then(crate::lens::fake).flatten()?))
            });
        match (want, &self.lens) {
            (Some((k, _)), Some(l)) if l.key == k => {}
            (Some((k, source)), _) => {
                let (rt, repaint) = (self.rt.handle(), self.repaint.clone());
                self.lens = Some(crate::lens::Lens::start(rt, repaint, k, source));
            }
            (None, _) => self.lens = None,
        }
    }

    /// Toolbar controls for the lens, where the camera has one that moves.
    fn lens_toolbar(&mut self, ui: &mut egui::Ui) {
        let Some(l) = &mut self.lens else { return };
        if l.place(LensPart::Zoom).is_none() && l.place(LensPart::Focus).is_none() {
            return;
        }
        ui.separator();
        menu_that_stays(ui, "Lens ▾", |ui| {
            for (part, label, hint) in [
                (
                    LensPart::Zoom,
                    "Zoom",
                    "Moves the camera's own lens, so recordings change too",
                ),
                (
                    LensPart::Focus,
                    "Focus",
                    "Many cameras focus by themselves after a zoom",
                ),
            ] {
                let Some(p) = l.place(part) else { continue };
                ui.label(label);
                ui.spacing_mut().slider_width = 180.0;
                let mut at = p.now;
                let slider = egui::Slider::new(&mut at, p.min..=p.max).show_value(false);
                let resp = ui.add(slider).on_hover_text(hint);
                let held = resp.is_pointer_button_down_on() || resp.dragged();
                l.slide(part, at, held);
            }
        });
        if let Some(e) = l.error() {
            ui.colored_label(ERROR_TEXT, "Lens failed").on_hover_text(e);
        }
    }

    /// The siren follows the selected live camera, like PTZ. Another camera, or leaving the
    /// single view, also withdraws the question.
    fn sync_siren(&mut self) {
        let want = self
            .control_target()
            .map(|(k, o)| (k, crate::siren::Source::Camera(o)))
            .or_else(|| {
                let k = self.arrangement.selected().filter(|_| !self.playback_on)?;
                let clip = self.channel(k).is_some_and(Channel::is_file);
                Some((k.to_owned(), clip.then(crate::siren::fake).flatten()?))
            });
        match (want, &self.siren) {
            (Some((k, _)), Some(s)) if s.key == k => {}
            (Some((k, source)), _) => {
                let (rt, repaint) = (self.rt.handle(), self.repaint.clone());
                self.siren = Some(crate::siren::Siren::start(rt, repaint, k, source));
            }
            (None, _) => self.siren = None,
        }
        if (self.settings_open || !self.arrangement.is_focused())
            && let Some(s) = &mut self.siren
        {
            s.answer(false);
        }
    }

    /// A question of the siren's or the pan/tilt menu's is open.
    fn camera_asked(&self) -> bool {
        self.siren.as_ref().is_some_and(|s| s.asking())
            || self.ptz.as_ref().is_some_and(|p| p.asking().is_some())
    }

    /// Toolbar button for the siren, where the camera has one.
    fn siren_toolbar(&mut self, ui: &mut egui::Ui) {
        use crate::siren::Outcome;
        /// How long the toolbar says that it was sounded.
        const SAID_FOR: Duration = Duration::from_secs(6);
        let Some(s) = self.siren.as_mut().filter(|s| s.available()) else {
            return;
        };
        ui.separator();
        let outcome = s.outcome();
        let sending = matches!(outcome, Some(Outcome::Sending));
        if ui
            .add_enabled(!sending, egui::Button::new("Siren…"))
            .on_hover_text("Sound the camera's siren (asks first)")
            .clicked()
        {
            s.ask();
        }
        match outcome {
            Some(Outcome::Sending) => {
                ui.spinner();
            }
            Some(Outcome::Sounded(at)) if at.elapsed() < SAID_FOR => {
                ui.label("Siren sounded");
                ui.ctx()
                    .request_repaint_after(SAID_FOR.saturating_sub(at.elapsed()));
            }
            Some(Outcome::Failed(why)) => {
                ui.colored_label(ERROR_TEXT, "Siren failed")
                    .on_hover_text(why);
            }
            _ => {}
        }
    }

    /// The question before the siren sounds, naming the camera.
    fn show_siren_question(&mut self, ctx: &egui::Context) {
        let Some(key) = self.siren.as_ref().filter(|s| s.asking()).map(|s| &s.key) else {
            return;
        };
        let name = self.channel(key).map_or("this camera", |c| &c.name);
        let question = format!("Sound the siren of {name}?");
        let detail = "It is loud, and everyone near the camera hears it. It stops by itself \
                      after a few seconds.";
        if let Some(yes) = ask(ctx, &question, detail, "Sound siren")
            && let Some(s) = &mut self.siren
        {
            s.answer(yes);
        }
    }

    /// Talk follows the selected live camera, like PTZ; selecting another stops any talk.
    fn sync_talk(&mut self) {
        if let Some(held) = self.fake_talk {
            let target = (!self.playback_on)
                .then(|| self.arrangement.selected().map(str::to_owned))
                .flatten();
            match (target, &self.talk) {
                (Some(k), Some(t)) if t.key == k => {}
                (Some(k), _) => {
                    self.talk = Some(crate::talk::Talk::fake(self.repaint.clone(), k, held))
                }
                (None, _) => self.talk = None,
            }
            return;
        }
        let want = self
            .control_target()
            .filter(|(k, _)| self.settings.controls.talk_for(k) != ControlMode::Hide);
        let want = want.map(|(k, o)| {
            let recorder = self.is_recorder(&k);
            let forced = self.settings.controls.talk_for(&k) == ControlMode::Show;
            (k, o, recorder, forced)
        });
        match (want, &self.talk) {
            // `forced` only changes what an NVR channel is asked, so a single camera isn't
            // asked again (or its talk cut) when the user flips Auto / Always show.
            (Some((k, _, recorder, forced)), Some(t))
                if t.key == k && t.recorder == recorder && (!recorder || t.forced == forced) => {}
            (Some((k, o, recorder, forced)), _) => {
                if let Some(d) = self.detected.get_mut(&k) {
                    d.talk = None;
                }
                self.talk = Some(crate::talk::Talk::start(
                    self.rt.handle(),
                    self.repaint.clone(),
                    k,
                    o,
                    recorder,
                    forced,
                ));
            }
            (None, _) => self.talk = None,
        }
        if let Some(t) = &self.talk
            && let Some(d) = t.detected()
        {
            self.detected.entry(t.key.clone()).or_default().talk = Some(d);
        }
    }

    /// Held keys (the arrows, T) may act on the camera shown alone: nothing else has
    /// the keyboard or is in front of it (a text field, the confirm dialog, a menu, the
    /// Add device window or Settings). Popups are known from the last frame.
    fn keys_for_camera(&self, ctx: &egui::Context) -> bool {
        !ctx.egui_wants_keyboard_input()
            && !self.settings_open
            && self.confirm.is_none()
            && !self.camera_asked()
            && !(self.login.is_some() && self.login_window)
            && !egui::Popup::is_any_open(ctx)
    }

    /// The camera shown alone pans and tilts.
    fn ptz_ready(&self) -> bool {
        !self.playback_on
            && self.ptz.as_ref().is_some_and(|p| {
                control_shown(self.settings.controls.ptz_for(&p.key), p.available())
            })
    }

    /// Toolbar controls for PTZ: speed, presets, and what the camera does by itself. A login
    /// that may only look gets the menu without anything to press.
    fn ptz_toolbar(&mut self, ui: &mut egui::Ui) {
        let ready = self.ptz_ready();
        let Some(p) = &mut self.ptz else { return };
        if !ready && !p.auto.to_look_at() {
            return;
        }
        ui.separator();
        ui.label("Pan/tilt");
        if ready {
            ui.add_sized(
                vec2(70.0, 18.0),
                egui::Slider::new(&mut self.ptz_speed, 1.0..=64.0).show_value(false),
            )
            .on_hover_text("Speed (hold an arrow on the picture, or an arrow key, to move)");
        }
        let presets = p.presets();
        let mut open = false;
        menu_that_stays(ui, "Presets ▾", |ui| {
            open = true;
            let may = !p.auto.view_only();
            if !may {
                ui.weak("The user you are signed in as may only look");
                ui.separator();
            }
            if presets.is_empty() {
                ui.weak("No presets yet");
            }
            for (id, name) in &presets {
                if ui.add_enabled(may, egui::Button::new(name)).clicked() {
                    p.goto(*id);
                    ui.close();
                }
            }
            ui.separator();
            ui.add_enabled_ui(may, |ui| {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.preset_name)
                            .hint_text("Name")
                            .desired_width(110.0),
                    );
                    let name = self.preset_name.trim().to_owned();
                    if ui
                        .add_enabled(!name.is_empty(), egui::Button::new("Save here"))
                        .on_hover_text("Save where the camera points now as a preset")
                        .clicked()
                    {
                        p.save(name);
                        self.preset_name.clear();
                        ui.close();
                    }
                });
            });
            crate::guard_ui::menu(ui, p, may);
        });
        if open {
            let just_opened = !std::mem::replace(&mut self.ptz_menu_open, true);
            p.auto.keep_looking(just_opened);
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        } else {
            self.ptz_menu_open = false;
            p.wait = None;
        }
        if let Some(e) = p.error().or_else(|| p.auto.error()) {
            ui.colored_label(ERROR_TEXT, "PTZ failed").on_hover_text(e);
        }
        crate::guard_ui::progress(ui, &p.auto);
    }

    /// The question before the guard point is saved or the camera calibrates, naming it.
    fn show_ptz_question(&mut self, ctx: &egui::Context) {
        let Some((question, key)) = self.ptz.as_ref().and_then(|p| Some((p.asking()?, &p.key)))
        else {
            return;
        };
        let name = self.channel(key).map_or("this camera", |c| &c.name);
        let (title, detail, verb) = crate::guard_ui::question(question, name);
        if let Some(yes) = ask(ctx, &title, detail, verb)
            && let Some(p) = &mut self.ptz
        {
            p.answer(yes);
        }
    }

    /// What a slot shows for a camera of a device that isn't signed in: "Connecting to …"
    /// or "… is offline".
    fn waiting_text(&self, key: &str) -> Option<String> {
        let k = self
            .known
            .iter()
            .find(|k| key.starts_with(&device_prefix(&k.host, k.port)))?;
        if self.connecting.iter().any(|c| c.info.same_device(k)) {
            Some(format!("Connecting to {}…", k.title()))
        } else {
            Some(format!("{} isn't signed in", k.title()))
        }
    }

    /// Every device the sidebar lists, in a steady order (by name): signed in,
    /// connecting, offline or signed out. None while replaying files.
    fn sidebar_devices(&self) -> Vec<SidebarDevice> {
        if self.channels.iter().any(Channel::is_file) {
            return Vec::new();
        }
        let mut out: Vec<SidebarDevice> = Vec::new();
        let mut add = |info: Remembered, state: DeviceState| {
            let prefix = device_prefix(&info.host, info.port);
            if !out.iter().any(|d| d.prefix == prefix) {
                out.push(SidebarDevice {
                    info,
                    prefix,
                    state,
                });
            }
        };
        for d in &self.devices {
            add(d.info.clone(), DeviceState::Connected);
        }
        for c in &self.connecting {
            add(c.info.clone(), DeviceState::Connecting);
        }
        for k in &self.known {
            let state = match self.offline.get(&device_prefix(&k.host, k.port)) {
                Some(o) => DeviceState::Offline(o.why.clone()),
                None => DeviceState::SignedOut,
            };
            add(k.clone(), state);
        }
        out.sort_by_cached_key(|d| (d.info.title().to_lowercase(), d.prefix.clone()));
        out
    }

    /// The sidebar's sections (see `groups`) for these devices.
    fn sidebar_sections(&self, devices: &[SidebarDevice]) -> Vec<groups::Section> {
        let cams_of = |prefix: &str| -> Vec<(String, String)> {
            self.channels
                .iter()
                .filter(|c| c.key.starts_with(prefix))
                .map(|c| (c.key.clone(), c.name.clone()))
                .collect()
        };
        let input: Vec<groups::DeviceIn> = devices
            .iter()
            .map(|d| groups::DeviceIn {
                prefix: d.prefix.clone(),
                cameras: matches!(d.state, DeviceState::Connected).then(|| cams_of(&d.prefix)),
                channel_count: d.info.channel_count,
            })
            .collect();
        let files: Vec<(String, String)> = self
            .channels
            .iter()
            .filter(|c| c.is_file())
            .map(|c| (c.key.clone(), c.name.clone()))
            .collect();
        groups::layout(&input, &files)
    }

    fn sidebar(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        self.sidebar_rect = Some(ui.max_rect());
        // Same header spacing as the alert and event panels on the right.
        ui.add_space(6.0);
        ui.horizontal(|ui| ui.strong("Cameras"));
        ui.add_space(4.0);
        let devices = self.sidebar_devices();
        let sections = self.sidebar_sections(&devices);
        let mut rows = Vec::new();
        let mut side = Vec::new();
        for section in &sections {
            ui.add_space(4.0);
            let folded = self.settings.groups.is_collapsed(&section.id);
            self.section_header(ui, section, &devices, folded, &mut side);
            if folded {
                continue;
            }
            ui.indent(("section", section.id.key()), |ui| {
                for row in &section.rows {
                    let r = match row {
                        groups::Row::Camera { key, .. } => {
                            self.camera_row(ui, &section.id, key, None, &mut side)
                        }
                        groups::Row::Device(d) => self.device_row(ui, &devices[*d], &mut side),
                    };
                    rows.extend(r);
                }
                if section.rows.is_empty()
                    && let groups::Header::Device(d) = section.header
                    && signed_out(&devices[d])
                {
                    ui.weak("Double-click to sign in");
                }
            });
        }
        self.sidebar_rows = rows;
        ui.add_space(8.0);
        if !self.channels.iter().any(Channel::is_file)
            && ui
                .button("+ Add device")
                .on_hover_text("Sign in to another NVR or camera; its cameras join the grid")
                .clicked()
        {
            side.push(SideAction::Add);
        }
        ui.add_space(4.0);
        ui.weak(
            "Click a camera to select it, double-click to watch it alone, or drag it onto \
             a tile.\nDrop a tile here to remove it.\nSign out or remove devices in \
             Settings → Devices.",
        );
        for a in side {
            self.side_action(a);
        }
        if self.playback_on
            && let Some(pb) = &mut self.playback
        {
            ui.add_space(8.0);
            ui.separator();
            ui.strong("Recordings");
            ui.add_space(4.0);
            pb.calendar(ui);
        }

        // The whole panel is a drop zone for removing a camera from the layout.
        let zone = ui.interact(ui.max_rect(), Id::unique("sidebar-drop"), Sense::hover());
        if let Some(p) = zone.dnd_hover_payload::<DragChannel>()
            && p.from_slot.is_some()
        {
            ui.painter().rect_stroke(
                ui.max_rect().shrink(2.0),
                4.0,
                Stroke::new(2.0, ACCENT),
                StrokeKind::Inside,
            );
        }
        if let Some(p) = zone.dnd_release_payload::<DragChannel>()
            && let Some(slot) = p.from_slot
        {
            actions.push(Action::Remove(slot));
        }
    }

    /// A section's header: fold arrow, then the device or the section's name.
    fn section_header(
        &self,
        ui: &mut egui::Ui,
        section: &groups::Section,
        devices: &[SidebarDevice],
        folded: bool,
        side: &mut Vec<SideAction>,
    ) {
        let resp = ui.horizontal(|ui| {
            let (_, arrow) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::click());
            egui::collapsing_header::paint_default_icon(ui, if folded { 0.0 } else { 1.0 }, &arrow);
            match section.header {
                groups::Header::Device(d) => device_line(ui, &devices[d], true),
                groups::Header::Devices => {
                    ui.strong("Devices");
                }
                groups::Header::Files => {
                    ui.strong("Files");
                }
            }
            arrow.clicked()
        });
        // A click anywhere on the header folds it, not only on the arrow.
        let arrow_clicked = resp.inner;
        let resp = resp.response.interact(Sense::click());
        if arrow_clicked || resp.clicked() {
            side.push(SideAction::Fold(section.id.clone()));
        }
        let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
        match section.header {
            groups::Header::Device(d) => {
                let dev = &devices[d];
                device_details(ui, dev, side);
                device_hover(resp.clone(), dev);
                if resp.double_clicked() && signed_out(dev) {
                    side.push(SideAction::SignIn(dev.info.clone()));
                }
            }
            groups::Header::Devices => {
                resp.on_hover_text("Single cameras (not on a recorder)");
            }
            groups::Header::Files => {}
        }
    }

    /// A camera in the list. `device`: the row is a single-camera device (adds the
    /// device's menu). Returns the row's rect (it can be dragged onto a tile).
    fn camera_row(
        &self,
        ui: &mut egui::Ui,
        section: &groups::SectionId,
        key: &str,
        device: Option<&SidebarDevice>,
        side: &mut Vec<SideAction>,
    ) -> Option<Rect> {
        let ch = self.channel(key)?;
        let st = self.status_of(ch);
        let slot = self.arrangement.slot_of(&ch.key);
        let payload = DragChannel {
            key: ch.key.clone(),
            from_slot: None,
        };
        // The row's background (selected or hovered) goes under its content: reserve it.
        let bg = ui.painter().add(egui::Shape::Noop);
        let row = ui
            .dnd_drag_source(
                Id::unique(("sidebar", section.key(), &ch.key)),
                payload,
                |ui| {
                    ui.horizontal(|ui| {
                        // Full width, so the whole row is clickable and highlighted.
                        ui.set_min_width(ui.available_width());
                        let (dot, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                        ui.painter()
                            .circle_filled(dot.center(), 4.0, status_color(st.as_ref()));
                        let place = match slot {
                            None => "not shown".to_owned(),
                            Some(s) if self.arrangement.grid_page_count() > 1 => {
                                format!("page {}", s / self.arrangement.grid_per_page() + 1)
                            }
                            Some(_) => String::new(),
                        };
                        // The bell sits at the right end: name and place stop short of it.
                        let room = vec2(
                            (ui.available_width() - BELL_SPACE).max(0.0),
                            ui.spacing().interact_size.y,
                        );
                        ui.allocate_ui_with_layout(
                            room,
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.add(egui::Label::new(&ch.name).selectable(false).truncate());
                                if !place.is_empty() {
                                    ui.weak(place);
                                }
                            },
                        );
                    })
                },
            )
            .response;
        let rect = row.rect;
        // Click selects (as on its tile), double-click watches it alone; press and move
        // still drags it onto a tile.
        let row = row
            .interact(Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        // The bell is registered after the row, so it is on top: a click on it toggles
        // the alerts without selecting the row, and pressing on it drags nothing (egui gives
        // click and drag to the last widget registered that senses both).
        let bell_hovered = if ch.is_file() {
            false
        } else {
            let muted = !self.settings.alerts.camera_on(&ch.key);
            let bell = ui
                .interact(
                    bell_rect(rect),
                    Id::unique(("bell", section.key(), &ch.key)),
                    Sense::click_and_drag(),
                )
                .on_hover_cursor(CursorIcon::PointingHand);
            if muted || row.hovered() || bell.hovered() {
                let color = if muted {
                    Color32::from_rgb(255, 180, 90)
                } else if bell.hovered() {
                    Color32::WHITE
                } else {
                    Color32::from_gray(150)
                };
                bell_icon(
                    ui.painter(),
                    bell.rect.center(),
                    muted,
                    Stroke::new(1.3, color),
                );
            }
            if bell.clicked() {
                side.push(SideAction::ToggleAlerts(ch.key.clone()));
            }
            let hovered = bell.hovered();
            bell.on_hover_text(bell_tip(muted, self.settings.alerts.enabled));
            hovered
        };
        if row.double_clicked() {
            side.push(SideAction::Open(ch.key.clone()));
        } else if row.clicked() {
            side.push(SideAction::Pick(ch.key.clone()));
        }
        let pick = self.sidebar_pick.as_deref();
        let marked = marked_row(
            pick,
            pick.is_some_and(|p| self.arrangement.slot_of(p).is_none()),
            self.arrangement.selected(),
        ) == Some(ch.key.as_str());
        let fill = if marked {
            Some(ACCENT.gamma_multiply(0.35))
        } else if row.hovered() {
            Some(Color32::from_white_alpha(10))
        } else {
            None
        };
        if let Some(fill) = fill {
            ui.painter().set(
                bg,
                egui::Shape::rect_filled(rect.expand2(vec2(2.0, 1.0)), 3.0, fill),
            );
        }
        if bell_hovered {
            return Some(rect);
        }
        row.on_hover_text({
            let state = st.map_or("Not streaming".to_owned(), |s| s.error.unwrap_or(s.state));
            let t = match &ch.model {
                Some(m) => format!("{m}\n{state}"),
                None => state,
            };
            match device {
                Some(d) => format!("{}\nSigned in as {}\n{t}", d.info.title(), d.info.user),
                None => t,
            }
        });
        Some(rect)
    }

    /// A single-camera device under Devices: its camera when signed in, else the device.
    fn device_row(
        &self,
        ui: &mut egui::Ui,
        d: &SidebarDevice,
        side: &mut Vec<SideAction>,
    ) -> Option<Rect> {
        if matches!(d.state, DeviceState::Connected)
            && let Some(ch) = self.channels.iter().find(|c| c.key.starts_with(&d.prefix))
        {
            return self.camera_row(ui, &groups::SectionId::Devices, &ch.key, Some(d), side);
        }
        let resp = ui
            .horizontal(|ui| device_line(ui, d, false))
            .response
            .interact(Sense::click());
        device_details(ui, d, side);
        device_hover(resp.clone(), d);
        if resp.double_clicked() && signed_out(d) {
            side.push(SideAction::SignIn(d.info.clone()));
        }
        None
    }

    fn side_action(&mut self, a: SideAction) {
        match a {
            SideAction::SignIn(info) => self.reconnect(info),
            SideAction::SignOut(prefix) => self.ask_confirm(prefix, Ask::SignOut),
            SideAction::Remove(prefix) => self.ask_confirm(prefix, Ask::Remove),
            SideAction::Add => self.open_add_device(None, None),
            SideAction::Fold(id) => self.settings.groups.toggle_collapsed(&id),
            SideAction::Pick(key) => {
                if self.arrangement.slot_of(&key).is_some() {
                    self.sidebar_pick = None;
                    self.arrangement.select_and_show(&key);
                } else {
                    self.sidebar_pick = Some(key);
                }
            }
            SideAction::ToggleAlerts(key) => self.settings.alerts.toggle_camera(&key),
            SideAction::Open(key) => {
                self.sidebar_pick = None;
                self.arrangement.place_first_free(&key);
                self.arrangement.focus_on(&key);
            }
        }
    }

    /// Ask to confirm `what` before doing it.
    fn ask_confirm(&mut self, prefix: String, what: Ask) {
        let title = self
            .known
            .iter()
            .find(|k| device_prefix(&k.host, k.port) == prefix)
            .map_or_else(|| prefix.trim_end_matches('/').to_owned(), |k| k.title());
        self.confirm = Some(Confirm {
            prefix,
            title,
            what,
        });
    }

    /// The question of [`Confirm`], while one is pending: a modal over the window. Escape or
    /// a click outside cancels it.
    fn show_confirm(&mut self, ctx: &egui::Context) {
        let Some(c) = &self.confirm else { return };
        let (question, detail, verb) = c.text();
        let answer = ask(ctx, &question, &detail, verb);
        if answer == Some(true) {
            let Some(c) = self.confirm.take() else { return };
            if let Ask::SetClock(_) = c.what {
                self.set_clock(&c.prefix, true);
                return;
            }
            if c.what == Ask::ClearEventClips {
                self.event_clips.clear();
                return;
            }
            if c.what == Ask::Restart {
                self.restart_device(&c.prefix);
                return;
            }
            if let Ask::DeleteUser(name) = c.what {
                let change = bc::bc_protocol::UserChange::delete(name);
                self.users
                    .change(self.rt.handle(), &self.repaint, &c.prefix, change);
                return;
            }
            self.remove_device(&c.prefix, true, c.what == Ask::Remove);
            // Removing or signing out of the last device opens the sign-in form.
            if self.login.is_some() {
                self.settings_open = false;
            }
        } else if answer == Some(false) {
            self.confirm = None;
        }
    }

    fn grid(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let area = ui.max_rect();
        let rects = self.arrangement.preset().cell_rects(area, 2.0);
        let visible = self.arrangement.visible();
        let dragging = egui::DragAndDrop::payload::<DragChannel>(ui.ctx());
        self.slot_rects = rects
            .iter()
            .enumerate()
            .map(|(i, r)| (self.arrangement.slot_index(i), *r))
            .collect();
        for (i, rect) in rects.iter().copied().enumerate() {
            let slot = self.arrangement.slot_index(i);
            let key = visible.get(i).cloned().flatten();
            let resp = ui.interact(rect, Id::unique(("slot", slot)), Sense::click_and_drag());
            // A camera shown alone has no grid to rearrange: no dragging or dropping.
            let focused = self.arrangement.is_focused();
            if let Some(k) = &key
                && !focused
            {
                resp.dnd_set_drag_payload(DragChannel {
                    key: k.clone(),
                    from_slot: Some(slot),
                });
            }

            match key.as_deref().and_then(|k| self.channel(k)).map(|c| {
                let (id, run) = self.run_ref(c);
                (id, c.name.clone(), run)
            }) {
                Some((id, name, run)) => self.draw_tile(ui, rect, id, &name, &run),
                None => {
                    // A camera of a device that isn't signed in (yet), or an empty slot.
                    let text = key
                        .as_deref()
                        .and_then(|k| self.waiting_text(k))
                        .unwrap_or_else(|| "Drag a camera here".to_owned());
                    let p = ui.painter();
                    p.rect_filled(rect, 0.0, Color32::from_gray(18));
                    p.text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        text,
                        FontId::proportional(13.0),
                        Color32::from_gray(90),
                    );
                }
            }

            // Double-click: this camera alone, or back to the grid. (Its first click has
            // already selected the camera; the second is counted here, not as a click.)
            // Applied after the loop: changing the layout now would make the remaining
            // tiles of this loop map to the same camera and toggle it straight back.
            if let Some(k) = &key
                && resp.double_clicked()
            {
                if !actions.iter().any(|a| matches!(a, Action::ToggleAlone(_))) {
                    actions.push(Action::ToggleAlone(k.clone()));
                }
            } else if let Some(k) = &key
                && !focused
                && resp.clicked()
            {
                // A click selects the camera (its sound plays); it stays selected until
                // another camera is clicked.
                self.arrangement.select(k);
                self.sidebar_pick = None;
            }
            if let Some(k) = &key
                && !focused
                && self.arrangement.selected() == Some(k.as_str())
            {
                // Accent outline, with a dark line inside so it shows on bright video.
                let p = ui.painter();
                p.rect_stroke(rect, 0.0, Stroke::new(3.0, ACCENT), StrokeKind::Inside);
                p.rect_stroke(
                    rect.shrink(3.0),
                    0.0,
                    Stroke::new(1.0, Color32::from_black_alpha(140)),
                    StrokeKind::Inside,
                );
            }

            if focused && let Some(c) = key.as_deref().and_then(|k| self.channel(k)) {
                let res = self.status_of(c).and_then(|s| s.res);
                let aspect = res.map_or(16.0 / 9.0, |(w, h)| w as f32 / h as f32);
                self.zoom_input(ui, &resp, fit(rect, aspect));
            }
            // PTZ and talk act on the selected camera, in the grid as well as alone. Their
            // controls sit on its tile when it's big enough; the keys work either way.
            if key.is_some() && key.as_deref() == self.arrangement.selected() {
                let room = rect.width() >= CONTROLS_MIN.x && rect.height() >= CONTROLS_MIN.y;
                if self.ptz_ready() {
                    // Hold an arrow on the pad, or (shown alone, where ←/→ don't turn the
                    // page) an arrow key, to move; let go to stop.
                    let pad = if room { ptz_pad(ui, rect) } else { None };
                    let keys = ui.input(|i| {
                        if !i.focused {
                            return None;
                        }
                        [
                            (egui::Key::ArrowLeft, Direction::Left),
                            (egui::Key::ArrowRight, Direction::Right),
                            (egui::Key::ArrowUp, Direction::Up),
                            (egui::Key::ArrowDown, Direction::Down),
                        ]
                        .into_iter()
                        .find(|(k, _)| i.key_down(*k))
                        .map(|(_, d)| d)
                    });
                    let dir = pad.or(if focused && self.keys_for_camera(ui.ctx()) {
                        keys
                    } else {
                        None
                    });
                    let speed = self.ptz_speed;
                    if let Some(p) = &mut self.ptz {
                        p.hold(dir, speed);
                    }
                    if dir.is_some() {
                        ui.ctx().request_repaint();
                    }
                }
                let keys_ok = self.keys_for_camera(ui.ctx());
                if !self.playback_on
                    && let Some(t) = &mut self.talk
                    && control_shown(self.settings.controls.talk_for(&t.key), t.available())
                {
                    // Hold the mic button, or T, to talk. Nothing goes out while the
                    // window isn't focused or a text field has the keys.
                    let button = room && crate::talk::mic_button(ui, rect, t.on_air());
                    let (focused, key) = ui.input(|i| (i.focused, i.key_down(egui::Key::T)));
                    t.hold(focused && (button || (key && keys_ok)));
                    if t.on_air() {
                        crate::talk::on_air_overlay(ui, rect);
                    }
                }
            }

            // Dim the tile that is being dragged away.
            if dragging.as_ref().is_some_and(|d| d.from_slot == Some(slot)) {
                ui.painter()
                    .rect_filled(rect, 0.0, Color32::from_black_alpha(160));
            }
            if let Some(p) = resp.dnd_hover_payload::<DragChannel>()
                && p.from_slot != Some(slot)
                && !focused
            {
                ui.painter().rect_stroke(
                    rect.shrink(1.5),
                    0.0,
                    Stroke::new(3.0, ACCENT),
                    StrokeKind::Inside,
                );
            }
            if let Some(p) = resp.dnd_release_payload::<DragChannel>()
                && !focused
            {
                match p.from_slot {
                    Some(from) if from != slot => actions.push(Action::Swap(from, slot)),
                    None => actions.push(Action::Place(p.key.clone(), slot)),
                    _ => {}
                }
            }
            if let Some(k) = &key {
                let pin = self.arrangement.pins.get(k).copied();
                let live = self
                    .channel(k)
                    .is_some_and(|c| matches!(c.source, Source::Live(_)));
                let fake = self.fake.is_some();
                resp.context_menu(|ui| {
                    ui.label(egui::RichText::new("Stream").weak());
                    for (label, p) in [
                        ("Auto (setting)", None),
                        ("HD (main)", Some(Pin::Hd)),
                        ("SD (sub)", Some(Pin::Sd)),
                    ] {
                        if ui.radio(pin == p, label).clicked() {
                            actions.push(Action::Pin(k.clone(), p));
                            ui.close();
                        }
                    }
                    ui.separator();
                    if (live || fake) && ui.button("Camera settings…").clicked() {
                        actions.push(Action::CameraSettings(k.clone()));
                        ui.close();
                    }
                    if ui.button("Remove from layout").clicked() {
                        actions.push(Action::Remove(slot));
                        ui.close();
                    }
                });
            }
        }
    }

    fn draw_tile(&mut self, ui: &egui::Ui, rect: Rect, id: u64, name: &str, key: &str) {
        let painter = ui.painter();
        painter.rect_filled(rect, 0.0, Color32::BLACK);
        let running = self.running.get(key).map(|r| r.tile.clone());
        let st = running.as_ref().map(|t| t.status());
        let new_frame = running.as_ref().and_then(|t| t.take_frame());
        if new_frame.is_some() {
            self.has_video.insert(id);
        }
        let res = st.as_ref().and_then(|s| s.res);
        // Shown alone: zoomable, and its picture is kept for a snapshot.
        let alone = self.arrangement.is_focused();
        if alone && let Some(f) = &new_frame {
            let pos = st.as_ref().and_then(|s| s.pos).filter(|_| self.playback_on);
            self.focus_frame = Some((name.to_owned(), f.clone(), pos));
        }
        if self.has_video.contains(&id) {
            let aspect = res.map_or(16.0 / 9.0, |(w, h)| w as f32 / h as f32);
            painter.add(egui_wgpu::Callback::new_paint_callback(
                fit(rect, aspect),
                VideoCallback {
                    tile: id,
                    new_frame,
                    view: if alone {
                        self.zoom.view()
                    } else {
                        crate::render::FULL_VIEW
                    },
                },
            ));
        }
        if self.settings.display.tile_names {
            overlay_text(
                painter,
                rect.min + vec2(8.0, 6.0),
                Align2::LEFT_TOP,
                name,
                15.0,
                Color32::WHITE,
            );
        }
        // The camera being heard: a speaker in the bottom-right corner (dim until its
        // audio arrives).
        if let (Some(t), Some(h)) = (&running, &self.heard)
            && Arc::ptr_eq(t, h)
        {
            let r = Rect::from_min_size(rect.right_bottom() - vec2(36.0, 28.0), vec2(28.0, 22.0));
            painter.rect_filled(r, 4.0, Color32::from_black_alpha(160));
            let color = if t.has_audio() {
                Color32::WHITE
            } else {
                Color32::from_gray(120)
            };
            speaker(
                painter,
                r.center() + vec2(-2.0, 0.0),
                1.0,
                true,
                Stroke::new(1.4, color),
            );
        }
        // An unencrypted connection is always flagged, even with stream details hidden.
        if !self.settings.display.tile_info
            && let Some(s) = &st
            && let Some(warning) = encryption_warning(s.encryption)
        {
            overlay_text(
                painter,
                pos2(rect.min.x + 8.0, rect.max.y - 6.0),
                Align2::LEFT_BOTTOM,
                warning,
                12.0,
                Color32::from_rgb(255, 180, 90),
            );
        }
        if self.settings.display.tile_info
            && let (Some(s), Some((w, h))) = (&st, res)
        {
            let info = tile_info_line(
                s.codec,
                (w, h),
                s.fps,
                s.backend,
                self.bandwidth.rates.get(key).copied(),
                s.encryption,
            );
            overlay_text(
                painter,
                pos2(rect.min.x + 8.0, rect.max.y - 6.0),
                Align2::LEFT_BOTTOM,
                &info,
                12.0,
                Color32::from_gray(220),
            );
        }
        if let Some(base) = key.split(['#', '@']).next()
            && let Some((kind, until)) = self.flash.get(base)
        {
            // Pulse for the 10 s after an alert.
            let left = until
                .saturating_duration_since(Instant::now())
                .as_secs_f32();
            let pulse = 0.55 + 0.45 * (left * std::f32::consts::TAU).sin().abs();
            painter.rect_stroke(
                rect.shrink(2.0),
                0.0,
                Stroke::new(4.0, kind.color().gamma_multiply(pulse)),
                StrokeKind::Inside,
            );
            overlay_text(
                painter,
                pos2(rect.max.x - 8.0, rect.min.y + 6.0),
                Align2::RIGHT_TOP,
                kind.label(),
                14.0,
                kind.color(),
            );
        }
        if !key.contains('@')
            && let Some(ev) = self.evidence.latest(key.split('#').next().unwrap_or(key))
            && (self.settings.labels.show_boxes || ev.test || self.tuning(key))
        {
            let video = fit(rect, res.map_or(16.0 / 9.0, |(w, h)| w as f32 / h as f32));
            let view = if alone {
                self.zoom.view()
            } else {
                crate::render::FULL_VIEW
            };
            if draw_evidence(painter, ev, video, view) {
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            }
        }
        let error = st.as_ref().and_then(|s| s.error.clone());
        let has_video = self.has_video.contains(&id);
        // Nothing recorded at the time the other cameras play: say so, over its last
        // picture, which isn't of this time.
        if let (None, Some(gap)) = (&error, st.as_ref().and_then(|s| s.gap)) {
            if has_video {
                painter.rect_filled(rect, 0.0, Color32::from_black_alpha(150));
            }
            let now = self.playback.as_ref().map_or(0, Playback::position);
            let title = gap_text(gap, now);
            let color = Color32::from_gray(200);
            status_block(ui, rect, &title, None, color, false, has_video);
        } else if !has_video || error.is_some() {
            let state = st.as_ref().map_or("starting…", |s| s.state.as_str());
            // Settled states with nothing to wait for get no spinner.
            let settled = state.contains("no camera") || state.contains("no more recordings");
            let retry = st.as_ref().and_then(|s| s.retry);
            let (title, detail, color) = match &error {
                Some(e) => (
                    retry_title(retry, Instant::now()),
                    Some(e.as_str()),
                    ERROR_TEXT,
                ),
                None => (sentence_case(state), None, Color32::from_gray(180)),
            };
            let block = status_block(
                ui,
                rect,
                &title,
                detail,
                color,
                error.is_none() && !settled,
                has_video,
            );
            if let (Some(r), Some(_)) = (retry, &error) {
                // The countdown ticks.
                ui.ctx().request_repaint_after(Duration::from_millis(500));
                let label = if r.at.is_some() { "Retry now" } else { "Retry" };
                let at = pos2(rect.center().x, block.bottom() + 22.0);
                if retry_button(ui, Id::unique(("retry", id)), at, label)
                    && let Some(t) = &running
                {
                    t.retry_now();
                }
            }
        }
    }

    /// Small live preview of the dragged camera under the pointer.
    fn drag_ghost(&self, ctx: &egui::Context) {
        let Some(p) = egui::DragAndDrop::payload::<DragChannel>(ctx) else {
            return;
        };
        let Some(pos) = ctx.pointer_interact_pos() else {
            return;
        };
        let Some(ch) = self.channel(&p.key) else {
            return;
        };
        ctx.set_cursor_icon(CursorIcon::Grabbing);
        let (gid, _) = self.run_ref(ch);
        let res = self.status_of(ch).and_then(|s| s.res);
        let aspect = res.map_or(16.0 / 9.0, |(w, h)| w as f32 / h as f32);
        let rect = Rect::from_min_size(pos + vec2(12.0, 12.0), vec2(200.0, 200.0 / aspect));
        let painter = ctx.layer_painter(LayerId::new(Order::Tooltip, Id::unique("drag-ghost")));
        painter.rect_filled(rect, 3.0, Color32::from_gray(25));
        if self.has_video.contains(&gid) {
            painter.add(egui_wgpu::Callback::new_paint_callback(
                rect,
                VideoCallback {
                    tile: gid,
                    new_frame: None,
                    view: crate::render::FULL_VIEW,
                },
            ));
        }
        painter.rect_stroke(rect, 3.0, Stroke::new(2.0, ACCENT), StrokeKind::Outside);
        overlay_text(
            &painter,
            rect.min + vec2(6.0, 4.0),
            Align2::LEFT_TOP,
            &ch.name,
            13.0,
            Color32::WHITE,
        );
    }
}

/// A device's dot, name and state, in a horizontal row.
fn device_line(ui: &mut egui::Ui, d: &SidebarDevice, strong: bool) {
    let (dot, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
    let color = match d.state {
        DeviceState::Connected => Color32::from_rgb(90, 200, 120),
        DeviceState::Connecting => Color32::from_rgb(230, 190, 80),
        DeviceState::Offline(_) => Color32::from_rgb(230, 100, 90),
        DeviceState::SignedOut => Color32::from_gray(110),
    };
    ui.painter().circle_filled(dot.center(), 4.0, color);
    let title = d.info.title();
    let text = match (&d.state, strong) {
        (DeviceState::SignedOut, _) => egui::RichText::new(title).weak(),
        (_, true) => egui::RichText::new(title).strong(),
        _ => egui::RichText::new(title),
    };
    ui.add(egui::Label::new(text).selectable(false));
    match d.state {
        DeviceState::Connecting => {
            ui.spinner();
        }
        DeviceState::SignedOut => {
            ui.weak("signed out");
        }
        _ => {}
    }
}

/// Under an offline device: why, and a Reconnect button.
fn device_details(ui: &mut egui::Ui, d: &SidebarDevice, side: &mut Vec<SideAction>) {
    if let DeviceState::Offline(why) = &d.state {
        ui.indent(("offline", &d.prefix), |ui| {
            ui.colored_label(ERROR_TEXT, why);
            if ui.small_button("Reconnect").clicked() {
                side.push(SideAction::SignIn(d.info.clone()));
            }
        });
    }
}

fn device_hover(resp: egui::Response, d: &SidebarDevice) {
    resp.on_hover_text(match &d.state {
        DeviceState::Connected => format!("Signed in as {}", d.info.user),
        DeviceState::Connecting => "Signing in…".to_owned(),
        DeviceState::Offline(_) => "Double-click to sign in again".to_owned(),
        DeviceState::SignedOut => "Double-click to sign in".to_owned(),
    });
}

/// Not signed in and not trying to: Sign in applies.
fn signed_out(d: &SidebarDevice) -> bool {
    matches!(d.state, DeviceState::SignedOut | DeviceState::Offline(_))
}

fn status_color(st: Option<&TileStatus>) -> Color32 {
    match st {
        None => Color32::from_gray(110),
        Some(s) if s.error.is_some() => Color32::from_rgb(230, 80, 70),
        Some(s) if s.res.is_some() => Color32::from_rgb(70, 200, 110),
        Some(s) if s.state.contains("no camera") => Color32::from_gray(60),
        Some(_) => Color32::from_rgb(230, 180, 60),
    }
}

/// A toolbar button drawn as a miniature of the preset's grid.
fn preset_button(ui: &mut egui::Ui, p: &Preset, selected: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(26.0, 20.0), Sense::click());
    let visuals = ui.style().interact_selectable(&resp, selected);
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        3.0,
        if selected {
            ACCENT.gamma_multiply(0.35)
        } else {
            visuals.bg_fill
        },
    );
    let color = if selected {
        ACCENT
    } else {
        visuals.fg_stroke.color
    };
    for cell in p.cell_rects(rect.shrink(3.0), 1.5) {
        painter.rect_stroke(cell, 0.0, Stroke::new(1.0, color), StrokeKind::Inside);
    }
    resp.on_hover_text(p.label)
}

#[derive(Clone, Copy)]
enum Icon {
    Bell,
    Gear,
    /// Sound on (waves) or off (a cross).
    Speaker(bool),
}

/// A toolbar toggle drawn with vector strokes, in the same style as the layout buttons
/// (emoji glyphs come out in colour on some systems and at mismatched sizes).
/// `badge` > 0 draws an unread count on the top-right corner.
fn icon_button(ui: &mut egui::Ui, icon: Icon, selected: bool, badge: usize) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(28.0, 20.0), Sense::click());
    let visuals = ui.style().interact_selectable(&resp, selected);
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        3.0,
        if selected {
            ACCENT.gamma_multiply(0.35)
        } else {
            visuals.bg_fill
        },
    );
    let color = if selected {
        ACCENT
    } else {
        visuals.fg_stroke.color
    };
    let stroke = Stroke::new(1.4, color);
    let c = rect.center();
    match icon {
        Icon::Bell => bell_icon(painter, c, false, stroke),
        Icon::Gear => {
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::TAU / 8.0;
                let d = vec2(a.cos(), a.sin());
                painter.line_segment([c + d * 4.5, c + d * 7.0], Stroke::new(2.4, color));
            }
            painter.circle_stroke(c, 4.8, stroke);
            painter.circle_stroke(c, 1.8, stroke);
        }
        Icon::Speaker(on) => speaker(painter, c + vec2(-2.0, 0.0), 1.0, on, stroke),
    }
    if badge > 0 {
        let text = if badge > 99 {
            "99+".to_owned()
        } else {
            badge.to_string()
        };
        let galley = painter.layout_no_wrap(text, FontId::proportional(9.5), Color32::BLACK);
        let size = vec2(galley.size().x.max(galley.size().y), galley.size().y) + vec2(4.0, 0.0);
        let pill = Rect::from_center_size(rect.right_top() + vec2(-3.0, 3.0), size);
        painter.rect_filled(pill, size.y / 2.0, Color32::from_rgb(255, 200, 90));
        painter.galley(pill.center() - galley.size() / 2.0, galley, Color32::BLACK);
    }
    resp
}

/// A bell centred on `c` (dome, flared rim and clapper), struck through when `crossed`.
fn bell_icon(painter: &egui::Painter, c: egui::Pos2, crossed: bool, stroke: Stroke) {
    let pts = vec![
        c + vec2(-5.5, 4.0),
        c + vec2(-4.0, 2.0),
        c + vec2(-4.0, -2.0),
        c + vec2(-2.5, -5.0),
        c + vec2(0.0, -6.0),
        c + vec2(2.5, -5.0),
        c + vec2(4.0, -2.0),
        c + vec2(4.0, 2.0),
        c + vec2(5.5, 4.0),
    ];
    painter.add(egui::Shape::closed_line(pts, stroke));
    painter.circle_filled(c + vec2(0.0, 6.0), 1.6, stroke.color);
    if crossed {
        painter.line_segment([c + vec2(-7.0, -7.0), c + vec2(7.0, 7.0)], stroke);
    }
}

/// Room kept free at the right end of a sidebar camera row for its bell.
const BELL_SPACE: f32 = 22.0;

/// Where a sidebar camera row's bell is.
fn bell_rect(row: Rect) -> Rect {
    Rect::from_center_size(
        egui::pos2(row.right() - 10.0, row.center().y),
        vec2(18.0, 18.0),
    )
}

/// The one sidebar camera row shown selected: a camera picked in the sidebar that has no
/// tile (`pick_unplaced`) wins over the grid's selection, so two rows never light up.
fn marked_row<'a>(
    pick: Option<&'a str>,
    pick_unplaced: bool,
    selected: Option<&'a str>,
) -> Option<&'a str> {
    pick.filter(|_| pick_unplaced).or(selected)
}

/// The bell's tooltip. `enabled`: alerts are on at all (Settings → Alerts).
fn bell_tip(muted: bool, enabled: bool) -> String {
    let tip = if muted {
        "Alerts muted for this camera. Click to turn them on"
    } else {
        "Mute alerts from this camera"
    };
    if enabled {
        tip.to_owned()
    } else {
        format!("{tip}\n(Alerts are off in Settings)")
    }
}

/// A speaker centred near `c`, `scale` 1 for toolbar size: sound waves when `on`, a cross
/// when off.
fn speaker(painter: &egui::Painter, c: egui::Pos2, scale: f32, on: bool, stroke: Stroke) {
    let p = |x: f32, y: f32| c + vec2(x, y) * scale;
    let body = vec![
        p(-5.0, -2.0),
        p(-2.5, -2.0),
        p(1.0, -5.0),
        p(1.0, 5.0),
        p(-2.5, 2.0),
        p(-5.0, 2.0),
    ];
    painter.add(egui::Shape::convex_polygon(
        body,
        stroke.color,
        Stroke::NONE,
    ));
    if on {
        for r in [3.5, 6.5] {
            let arc: Vec<_> = (-3..=3)
                .map(|i| {
                    let a = i as f32 * 0.25;
                    p(1.5 + r * a.cos(), r * a.sin())
                })
                .collect();
            painter.add(egui::Shape::line(arc, stroke));
        }
    } else {
        painter.line_segment([p(3.5, -2.5), p(8.5, 2.5)], stroke);
        painter.line_segment([p(3.5, 2.5), p(8.5, -2.5)], stroke);
    }
}

/// A menu with more in it than buttons: a click inside doesn't close it.
fn menu_that_stays(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui)) {
    use egui::containers::menu::{MenuButton, MenuConfig};
    let stays = egui::PopupCloseBehavior::CloseOnClickOutside;
    MenuButton::new(label)
        .config(MenuConfig::new().close_behavior(stays))
        .ui(ui, add);
}

/// Smallest tile that gets the PTZ pad and the mic button drawn on it (the pad is 90 px
/// square, 40 px above the bottom edge; the mic sits at the lower left).
const CONTROLS_MIN: egui::Vec2 = vec2(220.0, 160.0);

/// The pan/tilt pad in the lower right of the selected camera's tile: the arrow held down.
fn ptz_pad(ui: &mut egui::Ui, tile: Rect) -> Option<Direction> {
    let cell = 30.0;
    let size = cell * 3.0;
    let pad = Rect::from_min_size(tile.max - vec2(size + 16.0, size + 40.0), vec2(size, size));
    let p = ui.painter().clone();
    p.circle_filled(pad.center(), size / 2.0, Color32::from_black_alpha(110));
    let mut held = None;
    for (d, (col, row)) in [
        (Direction::Up, (1.0, 0.0)),
        (Direction::Left, (0.0, 1.0)),
        (Direction::Right, (2.0, 1.0)),
        (Direction::Down, (1.0, 2.0)),
    ] {
        let r = Rect::from_min_size(pad.min + vec2(col * cell, row * cell), vec2(cell, cell));
        let resp = ui
            .interact(
                r,
                Id::unique(("ptz", format!("{d:?}"))),
                Sense::click_and_drag(),
            )
            .on_hover_cursor(CursorIcon::PointingHand);
        let down = resp.is_pointer_button_down_on();
        if down {
            held = Some(d);
        }
        let c = r.center();
        let k = cell * 0.28;
        let pts = match d {
            Direction::Up => [
                c + vec2(0.0, -k),
                c + vec2(-k, k * 0.7),
                c + vec2(k, k * 0.7),
            ],
            Direction::Down => [
                c + vec2(0.0, k),
                c + vec2(k, -k * 0.7),
                c + vec2(-k, -k * 0.7),
            ],
            Direction::Left => [
                c + vec2(-k, 0.0),
                c + vec2(k * 0.7, k),
                c + vec2(k * 0.7, -k),
            ],
            _ => [
                c + vec2(k, 0.0),
                c + vec2(-k * 0.7, -k),
                c + vec2(-k * 0.7, k),
            ],
        };
        let color = if down {
            ACCENT
        } else if resp.hovered() {
            Color32::WHITE
        } else {
            Color32::from_gray(200)
        };
        p.add(egui::Shape::convex_polygon(
            pts.to_vec(),
            color,
            Stroke::NONE,
        ));
    }
    held
}

/// Largest rect with the given aspect ratio centred inside `outer`.
fn fit(outer: Rect, aspect: f32) -> Rect {
    let (w, h) = (outer.width(), outer.height());
    let size = if w / h > aspect {
        vec2(h * aspect, h)
    } else {
        vec2(w, w / aspect)
    };
    Rect::from_center_size(outer.center(), size)
}

pub(crate) const ERROR_TEXT: Color32 = Color32::from_rgb(255, 140, 120);

/// "connecting…" → "Connecting…"
fn sentence_case(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// What a playback tile without footage at `now` says.
fn gap_text(gap: pipeline::Gap, now: i64) -> String {
    use crate::clock::{Day, hms};
    match gap {
        pipeline::Gap::Until(t) => {
            let (day, today) = (Day::from_local(t), Day::from_local(now));
            let date = if day == today {
                String::new()
            } else {
                format!("{:04}-{:02}-{:02} ", day.year, day.month, day.day)
            };
            format!("No footage until {date}{}", hms(t))
        }
        pipeline::Gap::Over => "No more recordings".into(),
    }
}

/// A tile's state, centred: an optional spinner, a title and an optional detail line.
/// Over video (a stream that failed after playing) it sits on a dark backing.
fn status_block(
    ui: &egui::Ui,
    rect: Rect,
    title: &str,
    detail: Option<&str>,
    color: Color32,
    spinner: bool,
    backing: bool,
) -> Rect {
    let painter = ui.painter();
    let width = (rect.width() - 40.0).max(60.0);
    // Centred lines: with `halign = Center` a galley is laid out around x = 0, so it is
    // painted at the block's horizontal centre.
    let centred = |text: &str, size: f32, color: Color32| {
        let mut job = egui::text::LayoutJob::simple(
            text.to_owned(),
            FontId::proportional(size),
            color,
            width,
        );
        job.halign = egui::Align::Center;
        painter.layout_job(job)
    };
    let title_g = centred(title, 14.0, color);
    let detail_g = detail.map(|d| centred(d, 12.0, Color32::from_gray(150)));
    let spin = if spinner { 26.0 } else { 0.0 };
    let w = title_g
        .size()
        .x
        .max(detail_g.as_ref().map_or(0.0, |g| g.size().x));
    let h = spin + title_g.size().y + detail_g.as_ref().map_or(0.0, |g| g.size().y + 4.0);
    let block = Rect::from_center_size(rect.center(), vec2(w, h));
    if backing {
        painter.rect_filled(block.expand(10.0), 6.0, Color32::from_black_alpha(170));
    }
    let mut y = block.top();
    if spinner {
        let r = Rect::from_center_size(pos2(rect.center().x, y + 9.0), vec2(18.0, 18.0));
        egui::Spinner::new().size(18.0).paint_at(ui, r);
        y += spin;
    }
    let th = title_g.size().y;
    painter.galley(pos2(rect.center().x, y), title_g, color);
    if let Some(g) = detail_g {
        painter.galley(
            pos2(rect.center().x, y + th + 4.0),
            g,
            Color32::from_gray(150),
        );
    }
    block
}

/// Title of a tile whose connection failed: the countdown to the next attempt, or
/// "Couldn't connect" once only the user's Retry starts one.
fn retry_title(retry: Option<pipeline::Retry>, now: Instant) -> String {
    match retry {
        Some(pipeline::Retry {
            at: Some(at),
            attempt,
        }) => {
            let secs = at
                .saturating_duration_since(now)
                .as_secs_f32()
                .ceil()
                .max(1.0);
            format!("Reconnecting in {secs:.0} s (attempt {attempt})")
        }
        Some(pipeline::Retry { at: None, .. }) => "Couldn't connect".to_owned(),
        None => "No video".to_owned(),
    }
}

/// A small button centred on `center`, drawn over a tile (the tile's own response sits
/// underneath, so this one is created later and wins the click). True when clicked.
fn retry_button(ui: &egui::Ui, id: Id, center: egui::Pos2, label: &str) -> bool {
    let galley =
        ui.painter()
            .layout_no_wrap(label.to_owned(), FontId::proportional(13.0), Color32::WHITE);
    let rect = Rect::from_center_size(center, galley.size() + vec2(20.0, 10.0));
    let resp = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    let fill = if resp.hovered() {
        ACCENT
    } else {
        ACCENT.gamma_multiply(0.75)
    };
    let p = ui.painter();
    p.rect_filled(rect, 4.0, fill);
    p.galley(rect.center() - galley.size() / 2.0, galley, Color32::WHITE);
    resp.clicked()
}

/// How long a check's boxes stay on its tile, and how much of that they fade out in.
const BOXES_SHOWN: Duration = Duration::from_secs(10);
const BOXES_FADE: Duration = Duration::from_secs(3);

/// The latest check of each camera that judged an event. A "Test now" check is left out:
/// it is shown on the Tune tab, but must never be attached to a real alert.
fn judged_by_event(
    checks: Vec<Arc<crate::evidence::Evidence>>,
) -> HashMap<ChannelKey, Arc<crate::evidence::Evidence>> {
    checks
        .into_iter()
        .filter(|e| !e.test && e.event.is_some())
        .map(|e| (e.key.clone(), e))
        .collect()
}

/// Opacity (0..=1) of a check's boxes `age` after it was judged; 0 once they are gone.
fn boxes_opacity(age: Duration) -> f32 {
    if age >= BOXES_SHOWN {
        return 0.0;
    }
    let left = BOXES_SHOWN - age;
    (left.as_secs_f32() / BOXES_FADE.as_secs_f32()).min(1.0)
}

/// Draws `ev`'s boxes on the video rectangle `video` (under zoom `view`) with a "2 s ago"
/// tag, fading out. Returns whether anything is shown (the caller keeps repainting while it
/// fades).
fn draw_evidence(
    painter: &egui::Painter,
    ev: &crate::evidence::Evidence,
    video: Rect,
    view: [f32; 4],
) -> bool {
    let age = ev.at.elapsed();
    let alpha = boxes_opacity(age);
    if alpha <= 0.0 {
        return false;
    }
    crate::evidence_ui::paint_boxes(painter, ev, video, view, alpha, true);
    overlay_text(
        painter,
        video.left_top() + vec2(8.0, 26.0),
        Align2::LEFT_TOP,
        &format!("{} s ago", age.as_secs()),
        11.0,
        Color32::from_gray(210).gamma_multiply(alpha),
    );
    true
}

/// Whether the camera's device already has [`crate::watch::MAX_WATCH_PER_DEVICE`] cameras
/// watched (not counting this one).
fn watch_full(labels: &crate::settings::Labels, key: &str) -> bool {
    let prefix = |k: &str| k.rsplit_once("ch").map(|(p, _)| p.to_owned());
    let device = prefix(key);
    labels
        .watch
        .iter()
        .filter(|(k, on)| **on && k.as_str() != key && prefix(k) == device)
        .count()
        >= crate::watch::MAX_WATCH_PER_DEVICE
}

/// Overlay text on video: a translucent rounded backing keeps it legible on any picture.
fn overlay_text(
    p: &egui::Painter,
    pos: egui::Pos2,
    anchor: Align2,
    text: &str,
    size: f32,
    color: Color32,
) {
    let galley = p.layout_no_wrap(text.to_owned(), FontId::proportional(size), color);
    let rect = anchor.anchor_size(pos, galley.size());
    p.rect_filled(
        rect.expand2(vec2(5.0, 2.0)),
        4.0,
        Color32::from_black_alpha(150),
    );
    p.galley(rect.min, galley, color);
}

impl App {
    /// Draw the sign-in form; keeps the device list and password state in step with it.
    fn login_form(&mut self, ui: &mut egui::Ui) -> Option<LoginEvent> {
        let rt = self.rt.handle().clone();
        let form = self.login.as_mut()?;
        form.set_exceptions(&self.known);
        let ev = form.show(ui, &rt, &self.repaint);
        self.take_form_changes(ev.is_some());
        ev
    }

    /// Carry over what the form did to the devices and passwords it was given: devices
    /// forgotten (×), and saved passwords that expired or were rejected. `signed_in`: it
    /// has just finished.
    fn take_form_changes(&mut self, signed_in: bool) {
        let Some(form) = &self.login else { return };
        let still = form.devices().to_vec();
        let offered = std::mem::take(&mut self.login_offered);
        self.known.retain(|k| {
            !offered.iter().any(|o| o.same_device(k)) || still.iter().any(|d| d.same_device(k))
        });
        for d in &still {
            if let Some(k) = self.known.iter_mut().find(|k| k.same_device(d)) {
                k.saved_password = d.saved_password;
            }
        }
        self.login_offered = still;
        // Keep password-state changes (expired / rejected) for the next save.
        if !signed_in && !self.login_window {
            self.remembered = Some(form.saved().clone());
        }
    }

    /// The form signed in: keep (or drop) the password, and add the device.
    fn signed_in(&mut self, ev: LoginEvent) {
        let LoginEvent::SignedIn {
            session,
            mut remembered,
            remember,
            remember_unencrypted,
        } = ev;
        if remember {
            match creds::save(
                &remembered.user,
                &remembered.host,
                remembered.port,
                &session.password,
            ) {
                Ok(()) => remembered.saved_password = true,
                Err(e) => {
                    log::warn!("could not save the password to the keychain: {e}");
                    self.keychain_error = Some(format!(
                        "Couldn't save the password to the system keychain ({e}); \
                         you'll be asked for it next time."
                    ));
                }
            }
        } else {
            creds::forget(&remembered.user, &remembered.host, remembered.port);
        }
        self.login = None;
        self.login_window = false;
        let (host, port) = (remembered.host.clone(), remembered.port);
        self.add_device(session, remembered);
        if remember_unencrypted {
            // Only ever for this device (its address and port), see
            // `login::allows_unencrypted`.
            login::remember_unencrypted(&mut self.known, &host, port);
            // `add_device` took the flag from the list before it was set: the running
            // device's copy must agree with the list.
            for d in self
                .devices
                .iter_mut()
                .filter(|d| d.info.host == host && d.info.port == port)
            {
                d.info.allow_unencrypted = true;
            }
            if let Some(r) = self
                .remembered
                .as_mut()
                .filter(|r| r.host == host && r.port == port)
            {
                r.allow_unencrypted = true;
            }
        }
    }
}

// --- AI labels (#11): nvrlink's own labels --------------------------------------------------

/// The small "nvrlink" tag on an alert row labelled (or confirmed) by the detector.
fn nvrlink_tag(ui: &mut egui::Ui, row: Rect, origin: alerts::Origin) {
    let font = FontId::proportional(10.5);
    let galley = ui
        .painter()
        .layout_no_wrap("nvrlink".to_owned(), font, ACCENT);
    let size = galley.size() + vec2(10.0, 3.0);
    let rect = Rect::from_min_size(pos2(row.right() - size.x - 6.0, row.top() + 4.0), size);
    let p = ui.painter();
    p.rect_filled(rect, 4.0, ACCENT.gamma_multiply(0.18));
    p.galley(rect.min + vec2(5.0, 1.5), galley, ACCENT);
    let tip = if origin == alerts::Origin::Both {
        "The camera's label, confirmed by nvrlink's detector"
    } else {
        "Labelled by nvrlink's detector"
    };
    ui.interact(
        rect,
        ui.make_persistent_id(("nvrlink-tag", rect.min.y as i32)),
        Sense::hover(),
    )
    .on_hover_text(tip);
}

impl App {
    /// Starts the check of the stored model files (on a thread).
    fn start_model_check(&mut self) {
        if let Err(e) = self.model.start_check() {
            log::warn!("model check not started: {e}");
        }
    }

    /// `NVRLINK_FAKE_LABELS` (with fake devices): the first clip is a camera without
    /// built-in AI, the second one with, labels are on, and a motion start follows 3 s in.
    fn install_fake_labels(&mut self) {
        if !fake::labels_requested() {
            return;
        }
        let watch = fake::watch_requested();
        self.fake_labels = Some(FakeLabels {
            inject_at: (!watch).then(|| Instant::now() + Duration::from_secs(3)),
            enlarge: fake::enlarge_requested(),
        });
        self.panel_open = true;
        self.arrangement
            .select(&fake::no_ai_key(self.channels.len()));
        if self.right_tab == RightTab::Tune {
            // The tab's screenshot should show the sliders: Custom, equal to the preset.
            let tuning = crate::settings::Tuning::from_preset(self.settings.labels.sensitivity);
            self.settings
                .labels
                .set_custom(&fake::no_ai_key(self.channels.len()), Some(tuning));
        }
        self.settings.labels.enabled = true;
        self.settings.labels.show_boxes = true;
        if watch {
            self.settings
                .labels
                .set_watch(&fake::no_ai_key(self.channels.len()), true);
        }
        // Nothing real happens in a screenshot run: no desktop notification, no chime.
        self.settings.alerts.notify = false;
        self.settings.alerts.sound = false;
        // The first clip is the one that gets the alert (fake devices mute it otherwise).
        self.settings
            .alerts
            .set_camera(&fake::no_ai_key(self.channels.len()), true);
    }

    /// `NVRLINK_FAKE_ENLARGE` (with fake labels): once an alert has a picture, open it.
    fn fake_enlarge(&mut self, ctx: &egui::Context) {
        let Some(f) = self.fake_labels.as_mut().filter(|f| f.enlarge) else {
            return;
        };
        let Some((camera, ev)) = self.alerts.list().iter().find_map(|a| {
            let ev = self.evidence.for_alert(a.id)?;
            ev.picture.is_some().then(|| (a.camera.clone(), ev.clone()))
        }) else {
            return;
        };
        f.enlarge = false;
        self.detail = crate::evidence_ui::Detail::new(ctx, camera, ev);
    }

    /// The fake motion start of `NVRLINK_FAKE_LABELS`, once.
    fn inject_fake_edge(&mut self, edges: &mut Vec<(String, alerts::Edge)>) {
        let Some(f) = &mut self.fake_labels else {
            return;
        };
        if f.inject_at.is_none_or(|t| Instant::now() < t) {
            return;
        }
        f.inject_at = None;
        let key = fake::no_ai_key(self.channels.len());
        let Some((prefix, _)) = key.rsplit_once('/') else {
            return;
        };
        log::info!("fake labels: motion on {key}");
        edges.push((
            format!("{prefix}/"),
            alerts::Edge {
                channel: 0,
                kind: playback::Kind::Motion,
                active: true,
                at: crate::clock::now_display(),
                origin: alerts::Origin::Camera,
            },
        ));
    }

    /// Per frame: collect finished model jobs and make the detector thread match the
    /// settings (labels on, alerts on, a verified model file).
    fn sync_labels(&mut self, ctx: &egui::Context) {
        self.model_frame(ctx);
        let want = (self.settings.labels.enabled && self.settings.alerts.enabled)
            .then(|| {
                let spec = detect::find(&self.settings.labels.model).unwrap_or(&detect::MODELS[0]);
                let path = self.model.ready_path(spec).or_else(|| {
                    self.fake_labels
                        .as_ref()
                        .and_then(|_| fake::model_path(spec))
                })?;
                Some((spec, path))
            })
            .flatten();
        self.labeler
            .sync_model(want, self.settings.labels.detector_threads());
        self.labeler.set_log_checks(self.settings.labels.log_checks);
        self.sync_preroll();
        self.sync_watch();
        // Re-checks and event closes come from the merger's clock: wake up once a second
        // while it may matter, also when the detector stopped (held kinds still must pass).
        if self.labeler.ready() || self.labeler.has_events() {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    /// Makes the watched cameras match the settings.
    fn sync_watch(&mut self) {
        let plan = self.watch_plan();
        let wanted = plan.into_iter().filter_map(|(_, w)| w.ok()).collect();
        self.watcher.sync(wanted);
    }

    /// Every camera set to Always watch, with how to watch it or why it isn't watched now:
    /// that takes labels and alerts on, the camera's labels from nvrlink, and at most
    /// [`crate::watch::MAX_WATCH_PER_DEVICE`] per device.
    fn watch_plan(&self) -> Vec<(&Channel, Result<crate::watch::Want, &'static str>)> {
        use crate::settings::Mode;
        let labels = &self.settings.labels;
        let mut per_device: HashMap<&str, usize> = HashMap::new();
        let plan = |ch: &Channel| {
            if !labels.enabled {
                return Err("nvrlink's labels are off");
            }
            if !self.settings.alerts.enabled {
                return Err("alerts are off");
            }
            if !self.labeler.ready() {
                return Err("the detector isn't running");
            }
            if !matches!(
                self.mode_of_key(&ch.key),
                Some(Mode::Nvrlink | Mode::Either)
            ) {
                return Err("its labels come from the camera");
            }
            let tile = self.running_tile(&ch.key);
            let headless = match &ch.source {
                Source::Live(o) => Some(labeler::headless_opts(o, StreamKind::Sub)),
                _ => None,
            };
            if tile.is_none() && headless.is_none() {
                return Err("it has no video now");
            }
            Ok(crate::watch::Want {
                key: ch.key.clone(),
                tile,
                headless,
                pre_event: labels.pre_event,
            })
        };
        let mut out = Vec::new();
        for ch in self.channels.iter().filter(|c| labels.watching(&c.key)) {
            let mut want = plan(ch);
            if want.is_ok() {
                let prefix = ch.key.rsplit_once("ch").map_or("", |(p, _)| p);
                let n = per_device.entry(prefix).or_default();
                *n += 1;
                if *n > crate::watch::MAX_WATCH_PER_DEVICE {
                    want = Err("its device has the most cameras watched already");
                }
            }
            out.push((ch, want));
        }
        out
    }

    /// Keeps the pre-event ring on exactly for the live tiles of cameras that use nvrlink's
    /// labels (their events show frames from just before the alert).
    fn sync_preroll(&self) {
        for (rkey, r) in &self.running {
            let on = self.settings.labels.pre_event
                && !rkey.contains('@')
                && self
                    .mode_of_key(rkey.split('#').next().unwrap_or(""))
                    .is_some_and(|m| m != crate::settings::Mode::Camera);
            r.tile.set_preroll(on);
        }
    }

    /// Whether the camera has the recorder's own AI.
    fn ai_caps(&self, prefix: &str, key: &str, channel: u8) -> alerts::AiCaps {
        if self.fake_labels.is_some() {
            return if key == fake::no_ai_key(self.channels.len()) {
                alerts::AiCaps::NoAi
            } else {
                alerts::AiCaps::HasAi
            };
        }
        self.devices
            .iter()
            .find(|d| d.prefix == prefix)
            .and_then(|d| d.alert_service.as_ref())
            .map_or(alerts::AiCaps::Unknown, |svc| {
                alerts::caps_of(&svc.ai_caps(), channel)
            })
    }

    /// Where a camera's labels come from for an event starting now.
    fn label_mode(&self, prefix: &str, key: &str, channel: u8) -> crate::settings::Mode {
        let caps = self.ai_caps(prefix, key, channel);
        self.settings
            .labels
            .effective_source(key, caps, self.labeler.ready())
    }

    /// Carries out what the merger decided: alert edges go to the list, bursts start
    /// capturing.
    fn apply_label_actions(&mut self, actions: Vec<LabelAction>) {
        for action in actions {
            match action {
                LabelAction::Emit(key, e) => self.apply_edge(&key, &e),
                LabelAction::Burst { key, event, .. } => {
                    let burst = self.burst_for(key, event);
                    self.labeler.start(burst);
                }
            }
        }
    }

    /// Where to take a burst's frames: the camera's own running tile (live, any stream, also
    /// while hidden for a few seconds), else a headless sub-stream fetch for a live camera.
    fn burst_for(&self, key: ChannelKey, event: u64) -> Burst {
        let source = self.frame_source(&key);
        let mut cfg = labeler::config_for(&self.settings.labels, &self.settings.alerts, &key);
        if self.fake_labels.is_some() {
            // The offline clip barely sways: its still cars must count as moving, or the
            // screenshot runs would never get an alert. Fake runs only.
            cfg.movement = detect::CheckConfig::v060(detect::Preset::Normal).movement;
        }
        Burst {
            key,
            event,
            source,
            cfg,
        }
    }

    /// The tile or headless fetch a check of `key` reads its frames from.
    fn frame_source(&self, key: &str) -> Option<FrameSource> {
        // A shown tile first, then the watch's own stream (the same preview handle a
        // headless fetch would use), else a short fetch.
        let tile = self.running_tile(key).or_else(|| self.watcher.tile(key));
        match (tile, self.channels.iter().find(|c| c.key == key)) {
            (Some(t), _) => Some(FrameSource::Tile(t)),
            (
                None,
                Some(Channel {
                    source: Source::Live(o),
                    ..
                }),
            ) => {
                let stream = match self.settings.labels.check_stream_for(key) {
                    crate::settings::CheckStream::Sub => StreamKind::Sub,
                    crate::settings::CheckStream::Main => StreamKind::Main,
                };
                Some(FrameSource::Headless(labeler::headless_opts(o, stream)))
            }
            _ => None,
        }
    }

    /// The camera's running tile on any stream (also one hidden for a few seconds).
    fn running_tile(&self, key: &str) -> Option<Arc<Tile>> {
        ["#hd", "#sd", ""]
            .iter()
            .filter_map(|tag| self.running.get(&format!("{key}{tag}")))
            .map(|r| r.tile.clone())
            .find(|t| !t.stopped())
    }

    /// Where the labels of camera `key` (a live or fake-device camera) come from now.
    fn mode_of_key(&self, key: &str) -> Option<crate::settings::Mode> {
        self.channels.iter().find(|c| c.key == key)?;
        let (prefix, n) = key.rsplit_once("ch")?;
        Some(self.label_mode(prefix, key, n.parse().ok()?))
    }

    /// The Tune AI tab is open on camera `key` (a tile key, maybe with a stream tag).
    fn tuning(&self, key: &str) -> bool {
        self.panel_open
            && self.right_tab == RightTab::Tune
            && !self.playback_on
            && self.arrangement.selected() == key.split('#').next()
    }

    /// The Tune AI tab: the selected camera's limits, Test now and its last check.
    fn tune_tab(&mut self, ui: &mut egui::Ui) {
        let Some(key) = self.arrangement.selected().map(str::to_owned) else {
            ui.add_space(6.0);
            ui.weak("Click a camera to tune how nvrlink judges it.");
            return;
        };
        let Some(name) = self.channel(&key).map(|c| c.name.clone()) else {
            return;
        };
        let mode = self
            .mode_of_key(&key)
            .unwrap_or(crate::settings::Mode::Camera);
        let ev = self.evidence.latest(&key).cloned();
        let watch_full = watch_full(&self.settings.labels, &key);
        let action = egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.tune.show(
                    ui,
                    crate::tune_ui::TuneCtx {
                        key: &key,
                        name: &name,
                        mode,
                        labels: &mut self.settings.labels,
                        alerts: &mut self.settings.alerts,
                        evidence: ev.as_ref(),
                        test: self.labeler.test_state(&key),
                        detector_ready: self.labeler.ready(),
                        watch_full,
                        watch_cpu: self.watcher.cpu(&key),
                    },
                )
            })
            .inner;
        if let Some(crate::tune_ui::TuneAction::TestNow) = action {
            let source = self.frame_source(&key);
            let cfg = labeler::config_for(&self.settings.labels, &self.settings.alerts, &key);
            self.labeler.test(key, source, cfg);
        }
    }

    /// Camera sound packets handed to the sound output so far.
    fn sound_packets(&self) -> u64 {
        self.notifier.audio().packets()
    }

    /// A frame's upkeep before anything is drawn: camera names, alerts and their labels,
    /// and the controls that act on the selected camera. Draws nothing, so a hidden
    /// window does it too (see `frame_without_ui`). `release`: let go of a pan/tilt move
    /// or talk whose control wasn't drawn since the last call (once per drawn frame, see
    /// [`UnseenWork::release`]).
    fn before_drawing(&mut self, ctx: &egui::Context, release: bool) {
        // Here, so that it also counts while Settings covers the grid.
        self.bandwidth.sample(&self.running);
        self.take_names();
        self.follow_set_clocks();
        self.sync_alert_service();
        self.sync_labels(ctx);
        self.process_alerts();
        self.sync_ptz();
        if release && let Some(p) = &mut self.ptz {
            p.release_if_unseen();
        }
        self.sync_lens();
        self.sync_siren();
        self.sync_talk();
        if release && let Some(t) = &mut self.talk {
            t.release_if_unseen();
        }
    }

    /// A frame's upkeep after the grid has had its say: the pipelines that should run,
    /// which camera is heard, and where playback is. Draws nothing either.
    fn after_drawing(&mut self) {
        let visible: HashSet<ChannelKey> =
            self.arrangement.visible().into_iter().flatten().collect();
        self.sync_pipelines(&visible);
        self.sync_sound();
        // Zoom and the kept picture belong to the camera shown alone.
        // (Live and playback pictures of the same camera are different pictures.)
        let alone = self
            .arrangement
            .is_focused()
            .then(|| self.arrangement.focus.clone())
            .flatten()
            .map(|k| (k, self.playback_on));
        if alone != self.zoom_for {
            self.zoom = Default::default();
            self.focus_frame = None;
            self.zoom_for = alone;
        }
        // The playhead follows the camera last picked on the timeline or in the event list,
        // else the first camera on screen that reports a position.
        if self.playback_on {
            let follow = self.playback.as_ref().and_then(|pb| pb.follow.clone());
            let mut keys: Vec<ChannelKey> =
                self.arrangement.visible().into_iter().flatten().collect();
            keys.sort_by_key(|k| Some(k) != follow.as_ref());
            let pos = keys
                .iter()
                .filter_map(|k| self.channel(k))
                .filter_map(|c| self.status_of(c))
                // Not from one that waits for its next footage while others play.
                .find_map(|s| Some((s.pos.filter(|_| s.gap.is_none())?, s.state == "playing")));
            let waiting = keys
                .iter()
                .filter_map(|k| self.channel(k))
                .any(|c| self.status_of(c).is_some_and(|s| s.gap.is_some()));
            // Video from the current seek is on screen: queued timeline clicks may proceed.
            let video = self
                .arrangement
                .visible()
                .into_iter()
                .flatten()
                .filter_map(|k| self.channel(&k))
                .any(|c| self.status_of(c).is_some_and(|s| s.state == "playing"));
            if let Some(pb) = &mut self.playback {
                // All of them waiting: where the clock is going.
                let clock = || (pb.clock.reached_ms().div_euclid(1000), true);
                let pos = pos.or_else(|| waiting.then(clock));
                pb.report_position(pos.map(|p| p.0), pos.is_some_and(|p| p.1));
                pb.settle(video);
            }
            self.run_reel();
        }
    }

    /// A Moment goes on to its next event when one has ended.
    fn run_reel(&mut self) {
        let rows = self.visible_rows();
        let alone = self.arrangement.focus.as_deref();
        let alone = alone.filter(|_| self.arrangement.is_focused());
        if let Some(pb) = &mut self.playback
            && pb.run_reel(&rows, alone)
        {
            self.show_picked();
            (self.repaint)();
        }
    }

    /// An event was picked (list, timeline, ↑/↓), or a Moment went on to its next one: its
    /// camera is the selected one, for sound and "Save clip". The grid stays; a camera
    /// shown alone makes way for it.
    fn show_picked(&mut self) {
        let Some(pb) = self.playback.as_mut().filter(|_| self.playback_on) else {
            return;
        };
        if let Some(k) = pb.select_request.take() {
            if self.arrangement.is_focused() {
                self.arrangement.focus_on(&k);
            } else {
                self.arrangement.select(&k);
            }
        }
        // It was double-clicked: show its camera alone.
        if let Some(k) = pb.focus_request.take() {
            self.arrangement.focus_on(&k);
        }
    }

    /// The sign-in form's work that isn't drawing, for a window that is hidden: a
    /// sign-in that finishes there still adds its device.
    fn poll_login(&mut self) {
        let rt = self.rt.handle().clone();
        let Some(form) = self.login.as_mut() else {
            return;
        };
        form.set_exceptions(&self.known);
        let ev = form.poll(&rt, &self.repaint);
        self.take_form_changes(ev.is_some());
        if let Some(ev) = ev {
            self.signed_in(ev);
        }
    }

    /// What `ui` does apart from drawing, in the same order and with the same early
    /// exits, for a window that isn't being drawn: its cameras keep being served.
    fn frame_without_ui(&mut self, ctx: &egui::Context, release: bool) {
        self.poll_devices();
        self.poll_login();
        // The sign-in form fills the window: nothing is signed in yet.
        if self.login.is_some() && !self.login_window {
            return;
        }
        if self.start_playback
            && (!self.cameras().is_empty() || self.channels.iter().any(|c| c.is_file()))
        {
            self.start_playback = false;
            self.enter_playback();
        }
        self.before_drawing(ctx, release);
        // As in `ui`: while Settings covers the grid the pipelines are left as they are.
        if !self.settings_open {
            if self.playback_on {
                let cams = self.cameras();
                if let Some(pb) = &mut self.playback {
                    pb.update(&cams, self.rt.handle(), &self.repaint);
                }
            }
            self.after_drawing();
        }
    }
}

impl eframe::App for App {
    /// eframe calls this in every pass, and `ui` after it only when the window will be
    /// drawn. All the app's upkeep used to sit in `ui`, so with the window minimized or
    /// covered alerts went unnoticed and a device that finished signing in got no cameras
    /// until the window came back. A pass without a `ui` now does that upkeep here.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.sync_event_clips();
        let reported = ctx.input(|i| i.viewport().visible()) == Some(false);
        let work = self.unseen.logic(reported);
        // (One redraw that came late is not worth a line.)
        match (work.release, self.hidden) {
            (true, None) => {
                log::debug!("window out of sight: carrying on without drawing");
                self.hidden = Some((
                    Instant::now(),
                    self.bandwidth.received,
                    self.sound_packets(),
                ));
            }
            (_, Some((since, bytes, sound))) if !work.upkeep => {
                self.hidden = None;
                let line = format!(
                    "window shown again after {} s out of sight: {:.1} MB of video and sound \
                     arrived meanwhile, {} sound packets went to the sound output",
                    since.elapsed().as_secs(),
                    self.bandwidth.received.saturating_sub(bytes) as f64 / 1e6,
                    self.sound_packets().saturating_sub(sound)
                );
                // A longer absence goes in the log by default: the line shows whether
                // the cameras kept coming in.
                if since.elapsed() >= Duration::from_secs(10) {
                    log::info!("{line}");
                } else {
                    log::debug!("{line}");
                }
            }
            _ => {}
        }
        if work.upkeep {
            self.frame_without_ui(ctx, work.release);
            // (eframe draws a hidden window too when asked for a picture of it.)
            self.maybe_screenshot(ctx);
        }
        // Come back twice a second whatever else happens: a pass that turns out to have
        // no `ui` must be followed by one that does the upkeep, and what goes by the
        // clock (status text, alert ends, the hidden-pipeline grace) has to keep moving.
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let release = self.unseen.ui();
        let ctx = ui.ctx().clone();
        self.poll_devices();
        // The sign-in form: the whole window when nothing is signed in, else a window over
        // the app (Add device).
        if self.login.is_some() && !self.login_window {
            self.users.retain(&ctx, |_| false);
            self.maybe_screenshot(&ctx);
            let ev = egui::CentralPanel::default()
                .show(ui, |ui| self.login_form(ui))
                .inner;
            if let Some(ev) = ev {
                self.signed_in(ev);
                ctx.request_repaint();
            }
            if self.login.is_some() && !self.login_window {
                return;
            }
        }
        if self.login.is_some() && self.login_window {
            let mut open = true;
            let ev = egui::Window::new("Add device")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0))
                .show(&ctx, |ui| self.login_form(ui))
                .and_then(|r| r.inner)
                .flatten();
            if let Some(ev) = ev {
                self.signed_in(ev);
            } else if !open {
                self.login = None;
                self.login_window = false;
            }
        }
        // Keys that close an open menu (e.g. a tile's) don't also act on the grid. The
        // popup state is remembered from the last frame: this frame's menus aren't drawn yet.
        if !ctx.egui_wants_keyboard_input()
            && !self.settings_open
            && self.confirm.is_none()
            && !self.camera_asked()
            && !egui::Popup::is_any_open(&ctx)
        {
            // The arrows turn a pan/tilt camera shown alone instead. In the grid they
            // always turn the page (PTZ there is the pad only).
            let arrows = !(self.arrangement.is_focused() && self.ptz_ready());
            let (up, down) = ctx.input(|i| {
                if (arrows && i.key_pressed(egui::Key::ArrowRight))
                    || i.key_pressed(egui::Key::PageDown)
                {
                    self.arrangement.next_page();
                }
                if (arrows && i.key_pressed(egui::Key::ArrowLeft))
                    || i.key_pressed(egui::Key::PageUp)
                {
                    self.arrangement.prev_page();
                }
                (
                    i.key_pressed(egui::Key::ArrowUp),
                    i.key_pressed(egui::Key::ArrowDown),
                )
            });
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                if self.arrangement.is_focused() {
                    self.arrangement.unfocus();
                }
                if let Some(pb) = &mut self.playback {
                    pb.leave_reel();
                }
            }
            // I / O mark a clip in playback.
            if self.playback_on {
                let (mark_in, mark_out) =
                    ctx.input(|i| (i.key_pressed(egui::Key::I), i.key_pressed(egui::Key::O)));
                if let Some(pb) = &mut self.playback {
                    if mark_in {
                        pb.mark(false);
                    }
                    if mark_out {
                        pb.mark(true);
                    }
                }
            }
            // ↑ / ↓ step through the events in playback (↑ = later, as in the list).
            if self.playback_on && (up || down) {
                let rows = self.visible_rows();
                if let Some(pb) = &mut self.playback {
                    pb.step_event(&rows, up);
                }
            }
        }

        // File clips have no live camera, but `--playback` should still open the
        // timeline (the README shot uses that, with a scripted day).
        if self.start_playback
            && (!self.cameras().is_empty() || self.channels.iter().any(|c| c.is_file()))
        {
            self.start_playback = false;
            self.enter_playback();
        }
        let mut actions = Vec::new();
        self.before_drawing(&ctx, release);
        if !self.flash.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        egui::Panel::top("toolbar").show(ui, |ui| self.toolbar(ui));
        self.show_confirm(&ctx);
        self.show_siren_question(&ctx);
        self.show_ptz_question(&ctx);
        if self.settings_open {
            self.settings_page(ui);
            if self.screenshot.is_some() {
                // Nothing else repaints this page; keep the screenshot timer ticking.
                ctx.request_repaint_after(Duration::from_millis(200));
            }
            self.maybe_screenshot(&ctx);
            return;
        }
        // (A change already asked for is still made.)
        self.camera_settings = None;
        self.storage = Default::default();
        self.clocks.leave();
        self.sync_users(&ctx, false);
        if self.playback_on {
            let cams = self.cameras();
            let rows = self.visible_rows();
            if let Some(pb) = &mut self.playback {
                pb.update(&cams, self.rt.handle(), &self.repaint);
                egui::Panel::bottom("timeline").show(ui, |ui| {
                    ui.add_space(4.0);
                    pb.controls(ui, &rows);
                    ui.add_space(2.0);
                    pb.reel_bar(ui);
                    pb.timeline(ui, &rows);
                    ui.add_space(4.0);
                });
            }
        }
        // Nothing signed in: the sidebar is where devices sign in, so it always shows.
        if self.sidebar || self.devices.is_empty() {
            egui::Panel::left("cameras")
                .resizable(true)
                .default_size(200.0)
                .show(ui, |ui| self.sidebar(ui, &mut actions));
        }
        if !self.panel_open
            && let Some(pb) = &mut self.playback
        {
            pb.event_list_closed();
        }
        if self.panel_open {
            let rows = self.visible_rows();
            egui::Panel::right("events")
                .resizable(true)
                .default_size(260.0)
                .show(ui, |ui| match (&mut self.playback, self.playback_on) {
                    (Some(pb), true) => pb.event_list(ui, &rows),
                    _ => {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.selectable_value(&mut self.right_tab, RightTab::Alerts, "Alerts");
                            ui.selectable_value(&mut self.right_tab, RightTab::Tune, "Tune AI");
                        });
                        match self.right_tab {
                            RightTab::Alerts => {
                                self.alert_list(ui);
                                // Alerts count as seen once the pointer is over the list.
                                if ui.ui_contains_pointer() {
                                    self.alerts.mark_seen();
                                }
                            }
                            RightTab::Tune => self.tune_tab(ui),
                        }
                    }
                });
        }
        // "Save clip" in playback (controls or an event's menu).
        if let Some((key, a, b)) = self.playback.as_mut().and_then(|pb| pb.clip_request.take()) {
            self.save_clip(key.as_deref(), crate::clips::Span::Range(a, b));
        }
        self.show_picked();
        egui::CentralPanel::no_frame()
            .frame(egui::Frame::NONE.fill(Color32::from_gray(12)))
            .show(ui, |ui| self.grid(ui, &mut actions));
        self.drag_ghost(&ctx);
        self.fake_enlarge(&ctx);
        if let Some(d) = &mut self.detail
            && !d.show(&ctx)
        {
            self.detail = None;
        }

        for a in actions {
            match a {
                Action::CameraSettings(k) => {
                    self.camera_view.camera = Some(k);
                    self.settings_section = settings_ui::Section::Cameras;
                    self.settings_open = true;
                }
                Action::Swap(a, b) => self.arrangement.swap(a, b),
                Action::ToggleAlone(k) => {
                    if self.arrangement.is_focused() {
                        self.arrangement.unfocus();
                    } else {
                        self.arrangement.focus_on(&k);
                    }
                }
                Action::Place(k, s) => self.arrangement.place(&k, s),
                Action::Remove(s) => self.arrangement.remove(s),
                Action::Pin(k, Some(p)) => {
                    self.arrangement.pins.insert(k, p);
                }
                Action::Pin(k, None) => {
                    self.arrangement.pins.remove(&k);
                }
            }
        }
        self.after_drawing();

        self.maybe_screenshot(&ctx);
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let Some(t) = &self.test_drag else { return };
        if Instant::now() < t.at {
            return;
        }
        let Some(a) = self.drag_point(t.from) else {
            return; // geometry not known yet (or the point is not on screen)
        };
        let Some(to) = t.to else {
            // A hover: move there and stay.
            raw.events.push(egui::Event::PointerMoved(a));
            eprintln!("test hover at {a:?}");
            self.test_drag = None;
            ctx.request_repaint();
            return;
        };
        let Some(b) = self.drag_point(to) else {
            return;
        };
        let step = t.step;
        const MOVES: usize = 12;
        let ev = match step {
            0 => egui::Event::PointerMoved(a),
            1 => egui::Event::PointerButton {
                pos: a,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
            s if s < 2 + MOVES => {
                egui::Event::PointerMoved(a + (b - a) * ((s - 1) as f32 / MOVES as f32))
            }
            s if s == 2 + MOVES => egui::Event::PointerButton {
                pos: b,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            },
            _ => {
                // Channel indices, never keys: settings load from real storage even in
                // scripted runs, and their keys hold real device addresses.
                let row = |k: &str| self.channels.iter().position(|c| c.key == k);
                let slots: Vec<Option<usize>> = self
                    .arrangement
                    .slots
                    .iter()
                    .map(|s| s.as_deref().and_then(row))
                    .collect();
                let muted: Vec<usize> = (0..self.channels.len())
                    .filter(|&i| !self.settings.alerts.camera_on(&self.channels[i].key))
                    .collect();
                eprintln!(
                    "test drag done; slots (channel rows): {slots:?}; selected: {:?}; \
                     muted: {muted:?}",
                    self.arrangement.selected().and_then(row)
                );
                self.test_drag = None;
                return;
            }
        };
        raw.events.push(ev);
        if let Some(t) = &mut self.test_drag {
            t.step += 1;
        }
        ctx.request_repaint();
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        // Fake devices must never reach the saved device list or settings. A
        // `--screenshot` run uses defaults and must not write them back over the
        // real ones.
        if self.fake.is_some() || self.screenshot.is_some() {
            return;
        }
        eframe::set_value(storage, &self.storage_key, &self.arrangement);
        eframe::set_value(storage, "sidebar", &self.sidebar);
        eframe::set_value(storage, "panel", &self.panel_open);
        eframe::set_value(storage, crate::settings::STORAGE_KEY, &self.settings);
        if let Some(r) = &self.remembered {
            eframe::set_value(storage, login::STORAGE_KEY, r);
        }
        if self
            .channels
            .iter()
            .all(|c| matches!(c.source, Source::Live(_)))
        {
            eframe::set_value(storage, login::DEVICES_KEY, &self.known);
        }
    }

    /// Stop every pipeline and give the decoders a moment to release the GPU before the
    /// window (and its graphics device) goes away.
    fn on_exit(&mut self) {
        log::info!("window closing");
        self.stop_all();
    }
}

fn save_ppm(path: &std::path::Path, img: &egui::ColorImage) -> std::io::Result<()> {
    let [w, h] = img.size;
    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    out.reserve(w * h * 3);
    for px in &img.pixels {
        out.extend_from_slice(&[px.r(), px.g(), px.b()]);
    }
    std::fs::write(path, out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_test_check_is_never_offered_to_an_alert() {
        use crate::evidence::Evidence;
        let check = |event: Option<u64>| {
            std::sync::Arc::new(Evidence {
                key: "a/ch0".into(),
                event,
                test: event.is_none(),
                at: std::time::Instant::now(),
                wall: 0,
                via: "test",
                total_ms: 1,
                report: Default::default(),
                picture: None,
            })
        };
        let judged = super::judged_by_event(vec![check(Some(4)), check(None)]);
        assert_eq!(judged["a/ch0"].event, Some(4), "the test didn't replace it");
        assert!(super::judged_by_event(vec![check(None)]).is_empty());
    }

    #[test]
    fn detection_boxes_fade_out_over_ten_seconds() {
        use super::boxes_opacity;
        let secs = std::time::Duration::from_secs_f32;
        assert_eq!(boxes_opacity(secs(0.0)), 1.0);
        assert_eq!(boxes_opacity(secs(7.0)), 1.0);
        assert!((boxes_opacity(secs(8.5)) - 0.5).abs() < 1e-3);
        assert_eq!(boxes_opacity(secs(10.0)), 0.0);
        assert_eq!(boxes_opacity(secs(60.0)), 0.0);
    }

    #[test]
    fn a_control_follows_its_mode_before_what_the_camera_said() {
        use super::{ControlMode as M, control_shown};
        for detected in [false, true] {
            assert!(control_shown(M::Show, detected));
            assert!(!control_shown(M::Hide, detected));
            assert_eq!(control_shown(M::Auto, detected), detected);
        }
    }

    #[test]
    fn one_sidebar_row_is_marked() {
        use super::marked_row;
        // Picked in the sidebar (no tile) while another camera is selected in the grid.
        assert_eq!(marked_row(Some("a"), true, Some("b")), Some("a"));
        // The pick got a tile since: the grid's selection shows.
        assert_eq!(marked_row(Some("a"), false, Some("b")), Some("b"));
        assert_eq!(marked_row(None, false, Some("b")), Some("b"));
        assert_eq!(marked_row(None, false, None), None);
    }

    use super::*;

    /// What `logic` is told after each pass: `u` = a pass with a `ui`, `l` = one without.
    /// The first `logic` of the run comes with a `ui`, like any visible window.
    fn unseen_after(passes: &str, reported: bool) -> Vec<UnseenWork> {
        let mut unseen = Unseen::default();
        passes
            .chars()
            .map(|pass| {
                let work = unseen.logic(reported);
                if pass == 'u' {
                    unseen.ui();
                }
                work
            })
            .collect()
    }

    const IDLE: UnseenWork = UnseenWork {
        upkeep: false,
        release: false,
    };
    const UPKEEP: UnseenWork = UnseenWork {
        upkeep: true,
        release: false,
    };
    const UPKEEP_AND_RELEASE: UnseenWork = UnseenWork {
        upkeep: true,
        release: true,
    };

    #[test]
    fn a_restarted_pipeline_is_counted_from_its_start() {
        let key: ChannelKey = "192.0.2.10:9000/ch0#sd".into();
        let running = |bytes| {
            let tile = Tile::new(1, "Camera".into());
            tile.set_bytes(bytes);
            let r = Running {
                tile,
                hidden_since: None,
            };
            HashMap::from([(key.clone(), r)])
        };
        let mut b = Bandwidth::default();
        let mut sample = |r: &HashMap<ChannelKey, Running>| {
            b.since = Some(Instant::now() - Duration::from_secs(2));
            b.sample(r);
            b.received
        };
        let first = running(1_000);
        assert_eq!(sample(&first), 1_000);
        first[&key].tile.set_bytes(1_500);
        assert_eq!(sample(&first), 1_500);
        // Restarted: less than before, then more.
        assert_eq!(sample(&running(400)), 1_900);
        assert_eq!(sample(&running(900)), 2_800);
    }

    #[test]
    fn a_window_that_is_drawn_leaves_the_upkeep_to_ui() {
        assert_eq!(unseen_after("uuuu", false), [IDLE; 4]);
    }

    #[test]
    fn passes_without_a_ui_get_the_upkeep_one_pass_later() {
        // Nothing says the window is hidden (a Wayland compositor that stopped asking
        // for frames): the first pass without a `ui` is only known at the next one.
        assert_eq!(
            unseen_after("ullll", false),
            [IDLE, IDLE, UPKEEP, UPKEEP_AND_RELEASE, UPKEEP_AND_RELEASE]
        );
    }

    #[test]
    fn one_late_redraw_does_not_let_go_of_a_held_control() {
        // A visible window, one pass whose redraw came late, then drawing again: the
        // missed upkeep is made up, but a pan/tilt move being held is not cut.
        assert_eq!(unseen_after("ulu", false), [IDLE, IDLE, UPKEEP]);
        assert_eq!(unseen_after("uluu", false)[3], IDLE);
    }

    /// Whether a control held since the first pass is still held after `passes`: what
    /// `release_if_unseen` of the pan/tilt pad and of talk does.
    fn still_held_after(passes: &str) -> bool {
        let mut unseen = Unseen::default();
        let (mut seen, mut held) = (false, true);
        let mut let_go = |seen: &mut bool| held &= std::mem::replace(seen, false);
        for (i, pass) in passes.chars().enumerate() {
            if unseen.logic(false).release {
                let_go(&mut seen);
            }
            if pass == 'u' {
                // Nothing was held before the first pass drew it.
                if unseen.ui() && i > 0 {
                    let_go(&mut seen);
                }
                seen = true;
            }
        }
        held
    }

    #[test]
    fn two_late_redraws_do_not_let_go_of_a_held_control() {
        assert!(still_held_after("uuuu"));
        assert!(still_held_after("ulluu"));
        assert!(still_held_after("ulluullu"));
        // Out of sight for good.
        assert!(!still_held_after("ullll"));
    }

    #[test]
    fn a_window_the_system_reports_hidden_gets_the_upkeep_at_once() {
        assert_eq!(unseen_after("l", true), [UPKEEP_AND_RELEASE]);
    }

    #[test]
    fn tile_info_has_no_lock_and_warns_unless_video_is_encrypted() {
        let line = |e| tile_info_line(Some("H.264"), (640, 360), 15.0, Some("software"), None, e);
        assert_eq!(line(None), "H.264 640×360 · 15 fps · software");
        let full = line(Some(Encryption::FullAes));
        assert_eq!(full, "H.264 640×360 · 15 fps · software");
        let aes = line(Some(Encryption::Aes));
        assert!(aes.ends_with(" · ⚠ VIDEO NOT ENCRYPTED"), "{aes}");
        for e in [Encryption::None, Encryption::BcEncrypt, Encryption::Unknown] {
            assert!(line(Some(e)).ends_with(" · ⚠ NOT ENCRYPTED"), "{e:?}");
        }
        for e in [
            None,
            Some(Encryption::FullAes),
            Some(Encryption::Aes),
            Some(Encryption::None),
        ] {
            let l = line(e);
            assert!(!l.contains("🔒") && !l.contains(" AES"), "{l}");
        }
        assert_eq!(
            tile_info_line(None, (1, 1), 0.0, None, Some(850_000.0), None),
            "? 1×1 · 0 fps · ? · 850 kbit/s"
        );
    }

    #[test]
    fn confirmations_name_the_device_and_what_is_lost() {
        let c = Confirm {
            prefix: "192.0.2.10:9000/".into(),
            title: "Garage (192.0.2.10)".into(),
            what: Ask::Remove,
        };
        let (q, detail, verb) = c.text();
        assert_eq!(q, "Remove Garage (192.0.2.10)?");
        assert!(detail.contains("keychain") && detail.contains("layouts"));
        assert_eq!(verb, "Remove");
        let c = Confirm {
            what: Ask::SignOut,
            ..c
        };
        let (q, detail, verb) = c.text();
        assert_eq!(q, "Sign out of Garage (192.0.2.10)?");
        assert!(detail.contains("keychain") && detail.contains("stays listed"));
        assert_eq!(verb, "Sign out");
        let c = Confirm {
            what: Ask::Restart,
            ..c
        };
        let (q, detail, verb) = c.text();
        assert_eq!(q, "Restart Garage (192.0.2.10)?");
        assert!(detail.contains("records nothing"));
        assert_eq!(verb, "Restart");
        let c = Confirm {
            what: Ask::SetClock(crate::device_clock::Jump { by: 754, offset: 0 }),
            ..c
        };
        let (q, detail, verb) = c.text();
        assert_eq!(q, "Set the clock of Garage (192.0.2.10)?");
        assert!(detail.contains("12 min 34 s forward"));
        assert_eq!(verb, "Set the clock");
        let c = Confirm {
            what: Ask::DeleteUser("anna".into()),
            ..c
        };
        let (q, detail, verb) = c.text();
        assert_eq!(q, "Delete the user anna from Garage (192.0.2.10)?");
        assert!(detail.contains("any app"));
        assert_eq!(verb, "Delete");
    }

    #[test]
    fn retry_titles() {
        let now = Instant::now();
        let at = |ms| pipeline::Retry {
            at: Some(now + Duration::from_millis(ms)),
            attempt: 3,
        };
        assert_eq!(
            retry_title(Some(at(4_200)), now),
            "Reconnecting in 5 s (attempt 3)"
        );
        // Never "in 0 s" while the attempt is about to start.
        assert_eq!(
            retry_title(Some(at(0)), now),
            "Reconnecting in 1 s (attempt 3)"
        );
        let manual = pipeline::Retry {
            at: None,
            attempt: 6,
        };
        assert_eq!(retry_title(Some(manual), now), "Couldn't connect");
        assert_eq!(retry_title(None, now), "No video");
    }

    #[test]
    fn fit_keeps_aspect() {
        let r = fit(
            Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 100.0)),
            4.0 / 3.0,
        );
        assert!((r.width() / r.height() - 4.0 / 3.0).abs() < 1e-4);
        assert_eq!(r.height(), 100.0);
        assert_eq!(r.center(), pos2(200.0, 50.0));
    }

    #[test]
    fn sentence_case_capitalises_first_letter() {
        assert_eq!(sentence_case("connecting…"), "Connecting…");
        assert_eq!(sentence_case(""), "");
    }

    #[test]
    fn bitrate_never_shows_1000_kbit() {
        assert_eq!(bitrate(268_000.0), "268 kbit/s");
        assert_eq!(bitrate(999_400.0), "999 kbit/s");
        assert_eq!(bitrate(999_700.0), "1.0 Mbit/s");
        assert_eq!(bitrate(2_340_000.0), "2.3 Mbit/s");
    }
}
