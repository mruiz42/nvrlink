//! User settings: what the Settings page edits. Stored with the window state under
//! [`STORAGE_KEY`]; every field has a default, so settings saved by an older version (or
//! none at all) still load.

use std::collections::HashMap;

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
}
