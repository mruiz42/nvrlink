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
    fn camera_switches() {
        let mut a = Alerts::default();
        assert!(a.camera_on("x"));
        a.set_camera("x", false);
        assert!(!a.camera_on("x"));
        a.set_camera("x", true);
        assert!(a.camera_on("x") && a.cameras.is_empty());
    }
}
