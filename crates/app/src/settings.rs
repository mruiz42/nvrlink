//! User settings: what the Settings page edits. Stored with the window state under
//! [`STORAGE_KEY`]; every field has a default, so settings saved by an older version (or
//! none at all) still load.

use std::collections::HashMap;

use detect::{CheckConfig, Preset};
use serde::{Deserialize, Serialize};

use crate::layout::ChannelKey;

pub const STORAGE_KEY: &str = "settings";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub video: Video,
    pub display: Display,
    pub alerts: Alerts,
    pub sound: Sound,
    /// Which sidebar groups are folded.
    pub groups: crate::groups::Groups,
    /// nvrlink's own on-device labels (person / vehicle / animal).
    pub labels: Labels,
    /// Per-camera override of the PTZ pad and the mic button.
    pub controls: Controls,
    /// Event clips kept on this computer.
    pub event_clips: EventClips,
}

/// Event clips kept on this computer's disk. Off until the user turns it on: it is footage
/// that otherwise only someone who can sign in to the recorder sees.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EventClips {
    pub on: bool,
    /// Most they take on disk, in GB.
    pub size_gb: u32,
}

impl Default for EventClips {
    fn default() -> Self {
        Self {
            on: false,
            size_gb: 5,
        }
    }
}

/// Whether a camera's PTZ pad or mic button is shown (the choice in Settings, per camera).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlMode {
    /// Shown when the camera says it can. Stored as no entry.
    #[default]
    Auto,
    /// Always shown, whatever the camera says.
    Show,
    /// Never shown, and the camera isn't asked.
    Hide,
}

/// PTZ and talk overrides; cameras not listed are Auto.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Controls {
    ptz: HashMap<ChannelKey, ControlMode>,
    talk: HashMap<ChannelKey, ControlMode>,
}

impl Controls {
    pub fn ptz_for(&self, key: &str) -> ControlMode {
        self.ptz.get(key).copied().unwrap_or_default()
    }

    /// Choose a camera's PTZ mode; Auto removes the entry.
    pub fn set_ptz(&mut self, key: &str, mode: ControlMode) {
        set_mode(&mut self.ptz, key, mode);
    }

    pub fn talk_for(&self, key: &str) -> ControlMode {
        self.talk.get(key).copied().unwrap_or_default()
    }

    /// Choose a camera's talk mode; Auto removes the entry.
    pub fn set_talk(&mut self, key: &str, mode: ControlMode) {
        set_mode(&mut self.talk, key, mode);
    }
}

fn set_mode(map: &mut HashMap<ChannelKey, ControlMode>, key: &str, mode: ControlMode) {
    if mode == ControlMode::Auto {
        map.remove(key);
    } else {
        map.insert(key.to_owned(), mode);
    }
}

/// How strict the detector is about what counts as found. Maps to score, motion and box-size
/// limits in the detector.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sensitivity {
    Low,
    #[default]
    Normal,
    High,
}

/// Where the labels for a camera's alerts come from (the choice in Settings, per camera).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LabelSource {
    /// nvrlink for cameras without built-in AI, the camera's own otherwise. Stored as no entry.
    #[default]
    Automatic,
    Camera,
    Nvrlink,
    /// The union of both.
    Either,
    /// A camera kind alerts only if nvrlink found it too.
    Both,
}

/// What actually decides an event's labels once the camera's AI and the model are known.
/// Never "automatic".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Camera,
    Nvrlink,
    Either,
    Both,
}

/// nvrlink's own labels: the model, the sensitivity and the per-camera choices.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Labels {
    /// Run the detector. Off until the user turns it on (it needs a model download).
    pub enabled: bool,
    /// Catalog id of the chosen model (`detect::catalog`: "standard" or "accurate").
    pub model: String,
    pub sensitivity: Sensitivity,
    /// Cameras with a source other than Automatic (missing = Automatic).
    pub sources: HashMap<ChannelKey, LabelSource>,
    /// Cameras with their own sensitivity (missing = the shared one).
    pub camera_sensitivity: HashMap<ChannelKey, Sensitivity>,
    /// Draw what the last check found on the camera's tile (kept boxes and rejected ones).
    pub show_boxes: bool,
    /// Write every check to the log file (`nvrlink::checks`).
    pub log_checks: bool,
    /// Keep the last few frames of cameras using nvrlink's labels, so a check can look at
    /// the moments before the alert.
    pub pre_event: bool,
    /// CPU threads for the detector; 0 = Auto (half the cores, 1 to 4).
    pub threads: u8,
    /// Let a check also look at crops of small moving regions at the frame's own resolution.
    pub hd_crops: bool,
    /// Cameras with hand-set limits (missing = the camera's preset).
    pub custom: HashMap<ChannelKey, Tuning>,
    /// Cameras always watched, not only on a motion alert (only `true` is stored).
    pub watch: HashMap<ChannelKey, bool>,
    /// Which stream a camera's checks read when nothing is on screen (missing = Sub).
    pub check_stream: HashMap<ChannelKey, CheckStream>,
}

/// Most detector threads the setting offers (tract stops gaining well before this).
pub const MAX_THREADS: u8 = 8;

/// Which stream a check reads from a camera that isn't being shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckStream {
    #[default]
    Sub,
    Main,
}

/// How a class of object is judged, as the Tune AI tab edits it.
///
/// A value missing from the saved settings reads as "not a number", which
/// [`Tuning::clamped`] replaces with the camera's preset. Without a default here, one
/// missing value made the whole settings unreadable and everything went back to defaults.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClassTuning {
    /// Least detection score.
    pub score: f32,
    /// Least box height, in percent of the picture height.
    pub min_size_pct: f32,
}

impl Default for ClassTuning {
    fn default() -> Self {
        Self {
            score: f32::NAN,
            min_size_pct: f32::NAN,
        }
    }
}

/// A camera's hand-set limits.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tuning {
    pub person: ClassTuning,
    pub vehicle: ClassTuning,
    pub animal: ClassTuning,
    /// How far an object must move to count as moving, in box heights.
    pub movement: f32,
}

/// Nothing set: [`Tuning::clamped`] fills in the camera's preset.
impl Default for Tuning {
    fn default() -> Self {
        let class = ClassTuning::default();
        Self {
            person: class,
            vehicle: class,
            animal: class,
            movement: f32::NAN,
        }
    }
}

/// The range each Tune AI slider allows.
pub const SCORE_RANGE: std::ops::RangeInclusive<f32> = 0.30..=0.95;
pub const SIZE_RANGE: std::ops::RangeInclusive<f32> = 0.5..=50.0;
pub const MOVEMENT_RANGE: std::ops::RangeInclusive<f32> = 0.05..=2.0;

impl Tuning {
    /// The limits `preset` stands for, so Custom starts out equal to it.
    pub fn from_preset(p: Sensitivity) -> Self {
        let cfg = CheckConfig::preset(match p {
            Sensitivity::Low => Preset::Low,
            Sensitivity::Normal => Preset::Normal,
            Sensitivity::High => Preset::High,
        });
        let class = |label: detect::Label| {
            let r = cfg.rules[label as usize];
            ClassTuning {
                score: r.score,
                min_size_pct: r.min_size * 100.0,
            }
        };
        Self {
            person: class(detect::Label::Person),
            vehicle: class(detect::Label::Vehicle),
            animal: class(detect::Label::Animal),
            movement: match cfg.movement {
                detect::Movement::Track(t) => t.min_shift,
                // Not the preset's way of judging movement: the box-height shift Normal uses.
                detect::Movement::Luma { .. } => 0.3,
            },
        }
    }

    /// Every value inside its slider's range. A value that isn't a number (a hand-edited
    /// file) falls back to `preset`'s.
    pub fn clamped(self, preset: Sensitivity) -> Self {
        let base = Self::from_preset(preset);
        let fix = |v: f32, fallback: f32, range: &std::ops::RangeInclusive<f32>| {
            if v.is_finite() {
                v.clamp(*range.start(), *range.end())
            } else {
                fallback
            }
        };
        let class = |c: ClassTuning, b: ClassTuning| ClassTuning {
            score: fix(c.score, b.score, &SCORE_RANGE),
            min_size_pct: fix(c.min_size_pct, b.min_size_pct, &SIZE_RANGE),
        };
        Self {
            person: class(self.person, base.person),
            vehicle: class(self.vehicle, base.vehicle),
            animal: class(self.animal, base.animal),
            movement: fix(self.movement, base.movement, &MOVEMENT_RANGE),
        }
    }
}

impl Default for Labels {
    fn default() -> Self {
        Self {
            enabled: false,
            model: "standard".into(),
            sensitivity: Sensitivity::Normal,
            sources: HashMap::new(),
            camera_sensitivity: HashMap::new(),
            show_boxes: false,
            log_checks: true,
            pre_event: true,
            threads: 0,
            hd_crops: true,
            custom: HashMap::new(),
            watch: HashMap::new(),
            check_stream: HashMap::new(),
        }
    }
}

impl Labels {
    /// The camera's chosen source (Automatic when it has none).
    pub fn source_for(&self, key: &str) -> LabelSource {
        self.sources.get(key).copied().unwrap_or_default()
    }

    /// Choose a camera's source; Automatic removes the entry.
    pub fn set_source(&mut self, key: &str, source: LabelSource) {
        if source == LabelSource::Automatic {
            self.sources.remove(key);
        } else {
            self.sources.insert(key.to_owned(), source);
        }
    }

    /// The camera's sensitivity: its own, or the shared one.
    pub fn sensitivity_for(&self, key: &str) -> Sensitivity {
        self.camera_sensitivity
            .get(key)
            .copied()
            .unwrap_or(self.sensitivity)
    }

    /// Give the camera its own sensitivity, or (`None`) make it follow the shared one.
    pub fn set_camera_sensitivity(&mut self, key: &str, s: Option<Sensitivity>) {
        match s {
            Some(s) => self.camera_sensitivity.insert(key.to_owned(), s),
            None => self.camera_sensitivity.remove(key),
        };
    }

    /// Threads the detector uses: the setting, or what Auto means on this computer.
    pub fn detector_threads(&self) -> usize {
        match self.threads {
            0 => detect::auto_threads(),
            n => usize::from(n.min(MAX_THREADS)),
        }
    }

    /// The camera's hand-set limits, kept inside the sliders' ranges; `None` when it
    /// follows its preset.
    pub fn tuning_for(&self, key: &str) -> Option<Tuning> {
        self.custom
            .get(key)
            .map(|t| t.clamped(self.sensitivity_for(key)))
    }

    /// Give the camera hand-set limits, or (`None`) make it follow its preset again.
    pub fn set_custom(&mut self, key: &str, t: Option<Tuning>) {
        match t {
            Some(t) => self.custom.insert(key.to_owned(), t),
            None => self.custom.remove(key),
        };
    }

    /// Whether the camera is watched all the time.
    pub fn watching(&self, key: &str) -> bool {
        self.watch.get(key).copied().unwrap_or(false)
    }

    pub fn set_watch(&mut self, key: &str, on: bool) {
        if on {
            self.watch.insert(key.to_owned(), true);
        } else {
            self.watch.remove(key);
        }
    }

    /// The stream the camera's checks read when it isn't on screen.
    pub fn check_stream_for(&self, key: &str) -> CheckStream {
        self.check_stream.get(key).copied().unwrap_or_default()
    }

    /// Choose the stream; the default (Sub) removes the entry.
    pub fn set_check_stream(&mut self, key: &str, s: CheckStream) {
        if s == CheckStream::default() {
            self.check_stream.remove(key);
        } else {
            self.check_stream.insert(key.to_owned(), s);
        }
    }

    /// The mode for an event on `key`, given the channel's built-in AI and whether the
    /// detector is ready (labels on and model loaded).
    pub fn effective_source(
        &self,
        key: &str,
        caps: crate::alerts::AiCaps,
        model_ready: bool,
    ) -> Mode {
        effective_source(self.source_for(key), caps, model_ready)
    }
}

/// Resolve a camera's choice to the mode used for its events.
///
/// - Without a ready model every choice falls back to the camera's labels, or an AI camera
///   set to nvrlink would go silent.
/// - Automatic picks nvrlink only where the camera is known to have no AI.
/// - Either and Both mean nothing on a camera without AI (there are no camera labels to
///   add to or check), so they act as nvrlink there.
pub fn effective_source(
    setting: LabelSource,
    caps: crate::alerts::AiCaps,
    model_ready: bool,
) -> Mode {
    use crate::alerts::AiCaps;
    if !model_ready {
        return Mode::Camera;
    }
    match (setting, caps) {
        (LabelSource::Automatic, AiCaps::NoAi) => Mode::Nvrlink,
        (LabelSource::Automatic, _) | (LabelSource::Camera, _) => Mode::Camera,
        (LabelSource::Nvrlink, _) => Mode::Nvrlink,
        (LabelSource::Either | LabelSource::Both, AiCaps::NoAi) => Mode::Nvrlink,
        (LabelSource::Either, _) => Mode::Either,
        (LabelSource::Both, _) => Mode::Both,
    }
}

/// Camera sound (the toolbar's speaker button). Kept across restarts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sound {
    /// Hear the selected camera.
    pub on: bool,
    /// 0–1.
    pub volume: f32,
}

impl Default for Sound {
    fn default() -> Self {
        Self {
            on: false,
            volume: 0.8,
        }
    }
}

/// Which stream each tile plays.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Resolution {
    /// Main (HD) stream for big tiles, sub stream for small ones.
    #[default]
    Auto,
    /// Sub stream everywhere: lightest on the recorder and the network.
    AllSub,
    /// Main stream everywhere.
    AllMain,
}

impl Resolution {
    pub const ALL: [Resolution; 3] = [Resolution::Auto, Resolution::AllSub, Resolution::AllMain];

    pub fn label(self) -> &'static str {
        match self {
            Resolution::Auto => "Auto",
            Resolution::AllSub => "Always SD",
            Resolution::AllMain => "Always HD",
        }
    }

    pub fn help(self) -> &'static str {
        match self {
            Resolution::Auto => "HD for large tiles (single view, the big tile), SD for small ones",
            Resolution::AllSub => "Low-resolution sub stream on every tile",
            Resolution::AllMain => {
                "Full-resolution main stream on every tile (heavy on the recorder)"
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Video {
    pub resolution: Resolution,
    /// Use the GPU video decoder when there is one.
    pub hw_decoding: bool,
}

impl Default for Video {
    fn default() -> Self {
        Self {
            resolution: Resolution::Auto,
            hw_decoding: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Display {
    /// Codec, size, fps and bitrate at the bottom of each tile (an encryption warning
    /// shows regardless).
    pub tile_info: bool,
    /// Camera name at the top of each tile.
    pub tile_names: bool,
}

impl Default for Display {
    fn default() -> Self {
        Self {
            tile_info: true,
            tile_names: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Alerts {
    pub enabled: bool,
    /// Flash the camera's tile.
    pub highlight: bool,
    /// Add the alert to the alert list.
    pub list: bool,
    /// Desktop notification.
    pub notify: bool,
    /// Play a chime.
    pub sound: bool,
    /// 0.0 – 1.0
    pub volume: f32,
    /// Per event kind, indexed by `playback::Kind::index` (motion, animal, vehicle,
    /// person).
    pub kinds: [bool; 4],
    /// Cameras switched off for alerts (missing = on).
    pub cameras: HashMap<ChannelKey, bool>,
    /// Cameras with their own choice of kinds, indexed like `kinds` (missing = `kinds`).
    pub camera_kinds: HashMap<ChannelKey, [bool; 4]>,
    /// Further alerts for the same camera and kind within this many seconds extend the
    /// current one instead of raising a new one.
    pub cooldown_s: u32,
}

impl Default for Alerts {
    fn default() -> Self {
        Self {
            enabled: true,
            highlight: true,
            list: true,
            notify: true,
            sound: false,
            volume: 0.6,
            // Plain motion is noisy (trees, rain, headlights): off by default.
            kinds: [false, true, true, true],
            cameras: HashMap::new(),
            camera_kinds: HashMap::new(),
            cooldown_s: 30,
        }
    }
}

impl Alerts {
    pub fn camera_on(&self, key: &str) -> bool {
        self.cameras.get(key).copied().unwrap_or(true)
    }
    pub fn set_camera(&mut self, key: &str, on: bool) {
        if on {
            self.cameras.remove(key);
        } else {
            self.cameras.insert(key.to_owned(), false);
        }
    }

    /// Switch a camera's alerts on or off (the sidebar bell); the same setting as the
    /// per-camera list under Settings → Alerts.
    pub fn toggle_camera(&mut self, key: &str) {
        self.set_camera(key, !self.camera_on(key));
    }

    /// The kinds that alert on this camera: its own choice, or the one for all cameras.
    pub fn kinds_for(&self, key: &str) -> [bool; 4] {
        self.camera_kinds.get(key).copied().unwrap_or(self.kinds)
    }

    pub fn has_own_kinds(&self, key: &str) -> bool {
        self.camera_kinds.contains_key(key)
    }

    /// Give the camera its own kinds (starting from the shared choice), or (`false`) make
    /// it follow the shared choice again.
    pub fn set_own_kinds(&mut self, key: &str, own: bool) {
        if own {
            let start = self.kinds;
            self.camera_kinds.entry(key.to_owned()).or_insert(start);
        } else {
            self.camera_kinds.remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggling_a_camera_mutes_then_unmutes_it() {
        let mut a = Alerts::default();
        let key = "192.0.2.10:9000/ch0";
        a.toggle_camera(key);
        assert!(!a.camera_on(key));
        assert_eq!(a.cameras.get(key), Some(&false));
        assert!(a.camera_on("192.0.2.10:9000/ch1"));
        a.toggle_camera(key);
        assert!(a.camera_on(key));
        // Back to the default: nothing stored.
        assert!(a.cameras.is_empty());
    }

    #[test]
    fn defaults() {
        let s = Settings::default();
        assert_eq!(s.video.resolution, Resolution::Auto);
        assert!(s.video.hw_decoding);
        assert!(s.display.tile_info && s.display.tile_names);
        assert!(s.alerts.enabled && !s.alerts.sound);
        assert!(!s.alerts.kinds[crate::playback::Kind::Motion.index()]);
        assert!(s.alerts.kinds[crate::playback::Kind::Person.index()]);
    }

    #[test]
    fn round_trip() {
        let mut s = Settings::default();
        s.video.resolution = Resolution::AllMain;
        s.display.tile_info = false;
        s.alerts.set_camera("192.0.2.10:9000/ch1", false);
        let text = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&text).unwrap(), s);
    }

    #[test]
    fn partial_or_old_values_load() {
        // Saved by an older version: missing sections and fields take their defaults.
        let s: Settings = serde_json::from_str(r#"{"display": {"tile_info": false}}"#).unwrap();
        assert!(!s.display.tile_info);
        assert!(s.display.tile_names);
        assert_eq!(s.video, Video::default());
        assert_eq!(s.alerts, Alerts::default());
        let empty: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, Settings::default());
    }

    #[test]
    fn a_tuning_with_values_missing_keeps_the_other_settings() {
        // As eframe stores them.
        let s: Settings = ron::from_str(
            r#"(display: (tile_info: false), labels: (
                camera_sensitivity: {"a/ch0": Low},
                custom: {"a/ch0": (person: (score: 0.8), movement: 0.5)},
            ))"#,
        )
        .unwrap();
        assert!(!s.display.tile_info);
        // What is missing comes from the camera's own preset.
        let (t, low) = (
            s.labels.tuning_for("a/ch0").unwrap(),
            Tuning::from_preset(Sensitivity::Low),
        );
        assert_eq!((t.person.score, t.movement), (0.8, 0.5));
        assert_eq!(t.person.min_size_pct, low.person.min_size_pct);
        assert_eq!((t.vehicle, t.animal), (low.vehicle, low.animal));
    }

    #[test]
    fn camera_kinds_default_to_the_shared_choice() {
        use crate::playback::Kind;
        let mut a = Alerts::default();
        let (road, door) = ("192.0.2.10:9000/ch1", "192.0.2.10:9000/ch2");
        assert_eq!(a.kinds_for(road), a.kinds);
        // The road camera alerts on vehicles only.
        a.set_own_kinds(road, true);
        a.camera_kinds.get_mut(road).unwrap()[Kind::Person.index()] = false;
        a.camera_kinds.get_mut(road).unwrap()[Kind::Animal.index()] = false;
        assert!(a.kinds_for(road)[Kind::Vehicle.index()]);
        assert!(!a.kinds_for(road)[Kind::Person.index()]);
        // Changing the shared choice reaches cameras without their own.
        a.kinds[Kind::Motion.index()] = true;
        assert!(a.kinds_for(door)[Kind::Motion.index()]);
        assert!(!a.kinds_for(road)[Kind::Motion.index()]);
        // Back to the shared choice.
        a.set_own_kinds(road, false);
        assert_eq!(a.kinds_for(road), a.kinds);
        assert!(a.camera_kinds.is_empty());
    }

    #[test]
    fn settings_from_0_3_0_load_without_camera_kinds() {
        let s: Settings = serde_json::from_str(
            r#"{"alerts": {"enabled": true, "kinds": [true, true, true, true],
                "cameras": {"192.0.2.10:9000/ch1": false}, "cooldown_s": 30}}"#,
        )
        .unwrap();
        assert!(s.alerts.camera_kinds.is_empty());
        assert_eq!(s.alerts.kinds_for("192.0.2.10:9000/ch2"), [true; 4]);
    }

    #[test]
    fn labels_default_to_off_standard_normal() {
        let l = Settings::default().labels;
        assert!(!l.enabled);
        assert_eq!(l.model, "standard");
        assert_eq!(l.sensitivity, Sensitivity::Normal);
        assert!(l.sources.is_empty() && l.camera_sensitivity.is_empty());
        assert_eq!(l.source_for("any"), LabelSource::Automatic);
        assert_eq!(l.sensitivity_for("any"), Sensitivity::Normal);
    }

    #[test]
    fn settings_from_0_5_2_load_with_default_labels() {
        let s: Settings = serde_json::from_str(
            r#"{"video": {"resolution": "AllSub", "hw_decoding": false},
                "display": {"tile_info": true, "tile_names": false},
                "alerts": {"enabled": true, "highlight": true, "list": true, "notify": false,
                    "sound": true, "volume": 0.5, "kinds": [false, true, true, true],
                    "cameras": {"192.0.2.10:9000/ch1": false}, "camera_kinds": {},
                    "cooldown_s": 45},
                "sound": {"on": true, "volume": 0.3},
                "groups": {}}"#,
        )
        .unwrap();
        assert_eq!(s.labels, Labels::default());
        assert_eq!(s.video.resolution, Resolution::AllSub);
        assert_eq!(s.alerts.cooldown_s, 45);
        assert!(s.sound.on);
    }

    #[test]
    fn labels_round_trip_and_automatic_is_stored_as_no_entry() {
        let mut s = Settings::default();
        let (a, b) = ("192.0.2.10:9000/ch0", "192.0.2.10:9000/ch1");
        s.labels.enabled = true;
        s.labels.model = "accurate".into();
        s.labels.set_source(a, LabelSource::Both);
        s.labels.set_source(b, LabelSource::Nvrlink);
        s.labels.set_source(b, LabelSource::Automatic);
        s.labels.set_camera_sensitivity(a, Some(Sensitivity::High));
        assert_eq!(s.labels.sources.len(), 1, "Automatic leaves no entry");
        assert_eq!(s.labels.source_for(a), LabelSource::Both);
        assert_eq!(s.labels.sensitivity_for(a), Sensitivity::High);
        assert_eq!(s.labels.sensitivity_for(b), Sensitivity::Normal);
        let text = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&text).unwrap(), s);
        s.labels.set_camera_sensitivity(a, None);
        assert!(s.labels.camera_sensitivity.is_empty());
    }

    #[test]
    fn effective_source_per_setting_caps_and_model() {
        use crate::alerts::AiCaps::{HasAi, NoAi, Unknown};
        use LabelSource::*;
        let m = effective_source;
        // Model not ready: every choice falls back to the camera.
        for set in [Automatic, Camera, Nvrlink, Either, Both] {
            for caps in [NoAi, HasAi, Unknown] {
                assert_eq!(m(set, caps, false), Mode::Camera, "{set:?} {caps:?}");
            }
        }
        // Automatic: nvrlink only where the camera is known to have no AI.
        assert_eq!(m(Automatic, NoAi, true), Mode::Nvrlink);
        assert_eq!(m(Automatic, HasAi, true), Mode::Camera);
        assert_eq!(m(Automatic, Unknown, true), Mode::Camera);
        // Explicit choices hold regardless of caps...
        for caps in [NoAi, HasAi, Unknown] {
            assert_eq!(m(Camera, caps, true), Mode::Camera);
            assert_eq!(m(Nvrlink, caps, true), Mode::Nvrlink);
        }
        // ...except Either / Both, which mean nothing without camera AI.
        assert_eq!(m(Either, NoAi, true), Mode::Nvrlink);
        assert_eq!(m(Both, NoAi, true), Mode::Nvrlink);
        assert_eq!(m(Either, HasAi, true), Mode::Either);
        assert_eq!(m(Either, Unknown, true), Mode::Either);
        assert_eq!(m(Both, HasAi, true), Mode::Both);
        assert_eq!(m(Both, Unknown, true), Mode::Both);
    }

    #[test]
    fn labels_resolve_a_cameras_source_by_key() {
        use crate::alerts::AiCaps;
        let mut l = Labels::default();
        let key = "192.0.2.10:9000/ch2";
        assert_eq!(l.effective_source(key, AiCaps::NoAi, true), Mode::Nvrlink);
        l.set_source(key, LabelSource::Camera);
        assert_eq!(l.effective_source(key, AiCaps::NoAi, true), Mode::Camera);
    }

    #[test]
    fn camera_switches() {
        let mut a = Alerts::default();
        assert!(a.camera_on("x"));
        a.set_camera("x", false);
        assert!(!a.camera_on("x"));
        a.set_camera("x", true);
        assert!(a.camera_on("x") && a.cameras.is_empty());
    }

    #[test]
    fn control_modes_default_to_auto_and_auto_stores_nothing() {
        let mut c = Controls::default();
        let key = "192.0.2.10:9000/ch2";
        assert_eq!(c.ptz_for(key), ControlMode::Auto);
        c.set_ptz(key, ControlMode::Hide);
        c.set_talk(key, ControlMode::Show);
        assert_eq!(c.ptz_for(key), ControlMode::Hide);
        assert_eq!(c.talk_for(key), ControlMode::Show);
        assert_eq!(c.ptz_for("192.0.2.10:9000/ch3"), ControlMode::Auto);
        c.set_ptz(key, ControlMode::Auto);
        c.set_talk(key, ControlMode::Auto);
        assert_eq!(c, Controls::default());
    }

    #[test]
    fn controls_round_trip_and_older_settings_load() {
        let mut s = Settings::default();
        s.controls.set_ptz("192.0.2.10:9000/ch1", ControlMode::Show);
        let text = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&text).unwrap(), s);
        // Settings saved before `controls` existed (0.5.x, early 0.6.0 builds) have none.
        let old: Settings = serde_json::from_str(r#"{"labels": {"enabled": true}}"#).unwrap();
        assert_eq!(old.controls, Controls::default());
    }

    #[test]
    fn settings_of_0_6_0_load_with_the_new_label_defaults() {
        // Only the `labels` fields 0.6.0 wrote.
        let old: Settings = serde_json::from_str(
            r#"{"labels": {"enabled": true, "model": "accurate", "sensitivity": "High",
                "sources": {"a/ch0": "Nvrlink"}, "camera_sensitivity": {"a/ch1": "Low"}}}"#,
        )
        .unwrap();
        let l = &old.labels;
        assert!(l.enabled && l.sensitivity == Sensitivity::High);
        assert_eq!(l.source_for("a/ch0"), LabelSource::Nvrlink);
        assert!(!l.show_boxes && l.log_checks && l.pre_event && l.hd_crops);
        assert!(l.custom.is_empty() && l.watch.is_empty() && l.check_stream.is_empty());
    }

    #[test]
    fn tuning_watch_and_check_stream_round_trip() {
        let mut s = Settings::default();
        let mut t = Tuning::from_preset(Sensitivity::Low);
        t.person.score = 0.8;
        s.labels.set_custom("a/ch0", Some(t));
        s.labels.set_watch("a/ch0", true);
        s.labels.set_check_stream("a/ch0", CheckStream::Main);
        let text = serde_json::to_string(&s).unwrap();
        let back: Settings = serde_json::from_str(&text).unwrap();
        assert_eq!(back, s);
        assert_eq!(back.labels.tuning_for("a/ch0").unwrap().person.score, 0.8);
        assert!(back.labels.watching("a/ch0") && !back.labels.watching("a/ch1"));
        assert_eq!(back.labels.check_stream_for("a/ch0"), CheckStream::Main);
        // Defaults leave no entry behind.
        s.labels.set_custom("a/ch0", None);
        s.labels.set_watch("a/ch0", false);
        s.labels.set_check_stream("a/ch0", CheckStream::Sub);
        assert_eq!(s.labels, Labels::default());
    }

    #[test]
    fn tuning_is_clamped_and_a_nan_falls_back_to_the_preset() {
        let preset = Tuning::from_preset(Sensitivity::Normal);
        let mut t = preset;
        t.person.score = 7.0;
        t.vehicle.score = -1.0;
        t.animal.min_size_pct = 1000.0;
        t.person.min_size_pct = 0.0;
        t.movement = 99.0;
        let c = t.clamped(Sensitivity::Normal);
        assert_eq!((c.person.score, c.vehicle.score), (0.95, 0.30));
        assert_eq!((c.animal.min_size_pct, c.person.min_size_pct), (50.0, 0.5));
        assert_eq!(c.movement, 2.0);
        t.person.score = f32::NAN;
        t.movement = f32::INFINITY;
        t.vehicle.min_size_pct = f32::NAN;
        let c = t.clamped(Sensitivity::Normal);
        assert_eq!(c.person.score, preset.person.score);
        assert_eq!(c.vehicle.min_size_pct, preset.vehicle.min_size_pct);
        assert_eq!(c.movement, preset.movement);
        // A value in range is left alone.
        assert_eq!(preset.clamped(Sensitivity::Normal), preset);
    }

    #[test]
    fn detector_threads_follow_the_setting_and_auto_stays_small() {
        let mut l = Labels::default();
        assert!((1..=4).contains(&l.detector_threads()), "Auto");
        l.threads = 3;
        assert_eq!(l.detector_threads(), 3);
        l.threads = 200; // a hand-edited file
        assert_eq!(l.detector_threads(), usize::from(MAX_THREADS));
    }
}
