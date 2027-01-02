//! `NVRLINK_FAKE_DEVICES`: fake devices for offline screenshots of the sidebar and
//! Settings → Devices, built from `--file` test clips. Honoured only when every channel is
//! a test clip, so nothing real can be faked.
//!
//! The clips become the cameras of a recorder at 192.0.2.10 (FullAes; its first channel's
//! alerts muted in memory) and, with two or more clips, the last one a single camera at
//! 192.0.2.25 (not encrypted, with a remembered exception). Two more devices are listed:
//! 192.0.2.26 offline because it won't encrypt, and 192.0.2.27 signed out.
//! `NVRLINK_FAKE_DEVICES=offer` also opens the Add device window for 192.0.2.26 with the
//! encryption offer.
//!
//! In this mode the app saves nothing, never shows the real device list, and touches no
//! network or keychain: the cameras are file replays and the devices have no connection.

use bc::bc_protocol::Encryption;

use crate::app::device_prefix;
use crate::login::Remembered;

const ENV: &str = "NVRLINK_FAKE_DEVICES";

/// Documentation addresses only (RFC 5737), never a real device.
const RECORDER: &str = "192.0.2.10";
const CAMERA: &str = "192.0.2.25";
const OFFLINE: &str = "192.0.2.26";
const SIGNED_OUT: &str = "192.0.2.27";
const PORT: u16 = 9000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The fake devices.
    Devices,
    /// The fake devices, plus the encryption offer for the offline one.
    Offer,
}

/// The mode asked for, if any. `files_only`: every channel is a `--file` clip; otherwise
/// the switch is ignored (with a warning). `NVRLINK_FAKE_LABELS` needs the fake devices too,
/// so it asks for them when `NVRLINK_FAKE_DEVICES` isn't set.
pub fn mode(files_only: bool) -> Option<Mode> {
    let v = std::env::var(ENV).ok();
    decide(
        v.as_deref().or(labels_requested().then_some("1")),
        files_only,
    )
}

const LABELS_ENV: &str = "NVRLINK_FAKE_LABELS";

/// `NVRLINK_FAKE_LABELS=1` (honoured only together with the fake devices, see [`mode`]):
/// the first clip stands in for a camera without built-in AI and the second for one with,
/// a motion start is injected for the first, and the real detector labels it from the clip's
/// frames if a model file is at hand ([`model_path`]).
pub fn labels_requested() -> bool {
    switched_on(LABELS_ENV, std::env::var(LABELS_ENV).ok().as_deref())
}

/// A switch set to `value`: on for 1. Anything else is ignored, with a warning.
fn switched_on(name: &str, value: Option<&str>) -> bool {
    if let Some(v) = value.filter(|v| *v != "1") {
        log::warn!("{name}={v} isn't 1; ignored");
    }
    value == Some("1")
}

/// `NVRLINK_FAKE_ENLARGE=1` (only meaningful with fake labels, which gate its use): open the
/// first alert picture enlarged, for the screenshot of that window.
pub fn enlarge_requested() -> bool {
    const ENV: &str = "NVRLINK_FAKE_ENLARGE";
    switched_on(ENV, std::env::var(ENV).ok().as_deref())
}

/// `NVRLINK_FAKE_WATCH=1` (only meaningful with fake labels, which gate its use): watch the
/// first clip with "Always watch" instead of injecting a motion edge for it.
pub fn watch_requested() -> bool {
    const ENV: &str = "NVRLINK_FAKE_WATCH";
    switched_on(ENV, std::env::var(ENV).ok().as_deref())
}

const PLAYBACK_ENV: &str = "NVRLINK_FAKE_PLAYBACK";

/// `NVRLINK_FAKE_PLAYBACK=1` (honoured only with `--file` clips and no device, see the
/// call site): the timeline, calendar and event list show a scripted day. Nothing connects.
/// With `events` instead of 1, the cameras record only events.
pub fn playback_requested() -> bool {
    match std::env::var(PLAYBACK_ENV).ok().as_deref() {
        None => false,
        Some("1" | "events") => true,
        Some(v) => {
            log::warn!("{PLAYBACK_ENV}={v} isn't 1 or events; ignored");
            false
        }
    }
}

/// See [`playback_requested`].
pub fn playback_events_only() -> bool {
    std::env::var(PLAYBACK_ENV).is_ok_and(|v| v == "events")
}

/// The camera that gets the injected motion and counts as having no AI: the first clip.
pub fn no_ai_key(clips: usize) -> String {
    clip_key(0, clips)
}

/// A model file for the fake labels run, outside the store: `$NVRLINK_MODEL_DIR` or
/// `target/models`. The detector checks its SHA-256 before loading it as always.
pub fn model_path(spec: &detect::ModelSpec) -> Option<std::path::PathBuf> {
    let dir = std::env::var_os("NVRLINK_MODEL_DIR").map_or_else(
        || std::path::PathBuf::from("target/models"),
        std::path::PathBuf::from,
    );
    let path = dir.join(spec.file);
    path.is_file().then_some(path)
}

/// [`mode`] for the switch's value `v`.
fn decide(v: Option<&str>, files_only: bool) -> Option<Mode> {
    let v = v?;
    let m = match v {
        "1" => Mode::Devices,
        "offer" => Mode::Offer,
        _ => {
            log::warn!("{ENV}={v} isn't 1 or offer; ignored");
            return None;
        }
    };
    if !files_only {
        log::warn!("{ENV} works with --file test clips only; ignored");
        return None;
    }
    Some(m)
}

/// The key of the `i`th of `n` test clips: the last one (when there are two or more) is
/// the single camera, the others the recorder's channels.
pub fn clip_key(i: usize, n: usize) -> String {
    if n >= 2 && i == n - 1 {
        format!("{}ch0", device_prefix(CAMERA, PORT))
    } else {
        format!("{}ch{i}", device_prefix(RECORDER, PORT))
    }
}

/// The recorder camera whose alerts start muted.
pub fn muted_key() -> String {
    clip_key(0, 1)
}

/// How a fake device is listed.
#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// Signed in, with this encryption.
    Connected(Encryption),
    /// Offline: refused encryption.
    WontEncrypt,
    SignedOut,
}

pub struct Device {
    pub info: Remembered,
    pub state: State,
}

/// The fake devices for `clips` test clips (see the module docs).
pub fn devices(clips: usize) -> Vec<Device> {
    let info = |host: &str, label: &str, channel_count: usize| Remembered {
        host: host.to_owned(),
        port: PORT,
        user: "admin".to_owned(),
        label: label.to_owned(),
        channel_count,
        ..Default::default()
    };
    let camera_clips = usize::from(clips >= 2);
    let mut out = vec![Device {
        info: info(RECORDER, "Recorder", clips - camera_clips),
        state: State::Connected(Encryption::FullAes),
    }];
    if camera_clips == 1 {
        out.push(Device {
            info: Remembered {
                allow_unencrypted: true,
                ..info(CAMERA, "Porch", 1)
            },
            state: State::Connected(Encryption::None),
        });
    }
    out.push(Device {
        info: info(OFFLINE, "Garage", 1),
        state: State::WontEncrypt,
    });
    out.push(Device {
        info: info(SIGNED_OUT, "Shed", 1),
        state: State::SignedOut,
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_documentation_addresses() {
        for n in 1..=5 {
            for d in devices(n) {
                assert!(d.info.host.starts_with("192.0.2."), "{}", d.info.host);
            }
            for i in 0..n {
                assert!(clip_key(i, n).starts_with("192.0.2."));
            }
        }
        assert!(muted_key().starts_with("192.0.2.10:9000/"));
    }

    #[test]
    fn clips_split_between_recorder_and_camera() {
        assert_eq!(clip_key(0, 1), "192.0.2.10:9000/ch0");
        assert_eq!(clip_key(3, 5), "192.0.2.10:9000/ch3");
        assert_eq!(clip_key(4, 5), "192.0.2.25:9000/ch0");
        let d = devices(5);
        assert_eq!(d[0].info.channel_count, 4);
        assert_eq!(d[1].state, State::Connected(Encryption::None));
        // One clip: no single camera.
        assert!(devices(1).iter().all(|d| d.info.host != CAMERA));
    }

    #[test]
    fn mode_values_and_files_only() {
        assert_eq!(decide(Some("1"), true), Some(Mode::Devices));
        assert_eq!(decide(Some("offer"), true), Some(Mode::Offer));
        assert_eq!(decide(Some("yes"), true), None);
        assert_eq!(decide(None, true), None);
        // A real device among the channels: never fake.
        assert_eq!(decide(Some("1"), false), None);
        assert_eq!(decide(Some("offer"), false), None);
    }
}
