//! The full-screen Settings page: a section list on the left, the section on the right.
//! Changes apply immediately; the app saves them with the window state.

use eframe::egui::{self, Color32, RichText, vec2};

use crate::app::ERROR_TEXT;
use crate::layout::Pin;
use crate::playback::Kind;
use crate::settings::{Resolution, Settings};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Section {
    #[default]
    Account,
    Video,
    Display,
    Alerts,
    About,
}

impl Section {
    /// From a `--open-settings` name.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "account" | "devices" => Section::Account,
            "video" => Section::Video,
            "display" => Section::Display,
            "alerts" => Section::Alerts,
            "about" => Section::About,
            _ => return None,
        })
    }

    const ALL: [Section; 5] = [
        Section::Account,
        Section::Video,
        Section::Display,
        Section::Alerts,
        Section::About,
    ];
    fn label(self) -> &'static str {
        match self {
            Section::Account => "Devices",
            Section::Video => "Video",
            Section::Display => "Display",
            Section::Alerts => "Alerts",
            Section::About => "About",
        }
    }
}

/// What the page needs to know about the app.
pub struct Context<'a> {
    /// The devices: signed in, then remembered ones.
    pub devices: &'a [DeviceRow],
    /// Showing recordings from files (no devices).
    pub files_only: bool,
    /// The device's cameras, for the per-camera lists under Video and Alerts.
    pub cameras: &'a [Camera],
    /// Hardware decoding was turned off on the command line (`--hw off`).
    pub hw_forced_off: bool,
    /// Where alerts come from, and any notification / sound problems.
    pub alert_status: Vec<String>,
}

/// A device under Account (signed in or remembered).
pub struct DeviceRow {
    /// How its cameras' keys start (identifies it).
    pub prefix: String,
    pub title: String,
    pub user: String,
    pub state: RowState,
    /// What it agreed to at sign-in (connected devices only).
    pub encryption: Option<bc::bc_protocol::Encryption>,
    /// The user allowed it to connect without encryption (remembered exception).
    pub unencrypted_allowed: bool,
}

/// How a device's encryption is listed, with the tooltip that explains it; `None` when not
/// known (not signed in). Only `FullAes` gets the lock: it alone covers the video.
pub fn encryption_label(
    e: Option<bc::bc_protocol::Encryption>,
) -> Option<(&'static str, &'static str)> {
    use bc::bc_protocol::Encryption as E;
    Some(match e? {
        E::FullAes => ("🔒 Encrypted", "Commands and video are encrypted (AES)."),
        E::Aes => (
            "⚠ Video not encrypted",
            "Commands are encrypted (AES), but the device sends video unencrypted: anyone on \
             your network can watch it.",
        ),
        E::BcEncrypt => (
            "⚠ Not encrypted",
            "Only Reolink's weak scrambling (BCEncrypt): anyone on your network can watch the \
             video and read the commands.",
        ),
        E::None | E::Unknown => (
            "⚠ Not encrypted",
            "Anyone on your network can watch the video and read the commands.",
        ),
    })
}

/// Where a device's sign-in stands, for its row (and which button it gets).
pub enum RowState {
    Connected,
    /// Signing in now: no button (a second sign-in would only race the first).
    SigningIn,
    /// Couldn't sign in, and why: Reconnect.
    Offline(String),
    /// Remembered, not signed in: Sign in.
    SignedOut,
}

/// One camera in the per-camera lists.
pub struct Camera {
    pub key: String,
    pub name: String,
    pub model: Option<String>,
    /// Its HD/SD pin (the same as the tile menu's), if any.
    pub pin: Option<Pin>,
}

pub enum Action {
    Close,
    /// Sign out of the device with this key prefix (forgets its saved password).
    SignOut(String),
    /// Sign in to a remembered device (key prefix).
    SignIn(String),
    /// Sign out of a device and forget it (key prefix).
    Remove(String),
    /// Open the Add device window.
    AddDevice,
    /// Drop the device's encryption exception (key prefix).
    ForgetUnencrypted(String),
    /// Drop every camera's HD/SD pin, so all follow the Stream quality setting.
    ClearPins,
    /// Pin a camera to HD or SD, or (`None`) let it follow the Stream quality setting.
    Pin(String, Option<Pin>),
}

const ACCENT: Color32 = Color32::from_rgb(64, 156, 255);
/// The tiles' "not encrypted" orange.
const WARNING_TEXT: Color32 = Color32::from_rgb(255, 180, 90);

pub fn show(
    ui: &mut egui::Ui,
    section: &mut Section,
    s: &mut Settings,
    cx: &Context,
) -> Option<Action> {
    let mut action = None;
    ui.add_space(10.0);
    ui.horizontal(|ui| {
        if ui
            .button("Back")
            .on_hover_text("Back to the cameras (Esc)")
            .clicked()
        {
            action = Some(Action::Close);
        }
        ui.add_space(8.0);
        ui.heading("Settings");
    });
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        action = Some(Action::Close);
    }
    ui.add_space(8.0);
    ui.separator();
    ui.add_space(4.0);

    ui.horizontal_top(|ui| {
        // Section list.
        ui.vertical(|ui| {
            ui.set_width(170.0);
            for sec in Section::ALL {
                let selected = *section == sec;
                let text = RichText::new(sec.label()).size(15.0);
                if ui
                    .add(egui::Button::selectable(selected, text).min_size(vec2(160.0, 30.0)))
                    .clicked()
                {
                    *section = sec;
                }
            }
        });
        ui.separator();
        // Section content.
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.set_max_width(640.0);
                    ui.add_space(4.0);
                    match section {
                        Section::Account => account(ui, cx, &mut action),
                        Section::Video => video(ui, s, cx, &mut action),
                        Section::Display => display(ui, s),
                        Section::Alerts => alerts(ui, s, cx),
                        Section::About => about(ui),
                    }
                });
            });
    });
    action
}

fn title(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(18.0).strong());
    ui.add_space(6.0);
}

fn help(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).weak().size(12.5));
}

fn group(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style())
        .inner_margin(12.0)
        .corner_radius(6.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
    ui.add_space(10.0);
}

/// A switch with a description underneath.
fn toggle(ui: &mut egui::Ui, value: &mut bool, label: &str, description: &str) {
    ui.checkbox(value, RichText::new(label).size(14.0));
    ui.indent(label, |ui| help(ui, description));
    ui.add_space(4.0);
}

fn account(ui: &mut egui::Ui, cx: &Context, action: &mut Option<Action>) {
    title(ui, "Devices");
    group(ui, |ui| {
        if cx.files_only {
            ui.label("Not signed in to a device (showing recordings from files).");
            return;
        }
        if cx.devices.is_empty() {
            ui.label("No devices yet.");
        }
        for d in cx.devices {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&d.title).size(14.0));
                match &d.state {
                    RowState::Connected => ui.weak(format!("as {}", d.user)),
                    RowState::SigningIn => ui.weak("signing in…"),
                    RowState::Offline(why) => ui.colored_label(ERROR_TEXT, why),
                    RowState::SignedOut => ui.weak("signed out"),
                };
                if let RowState::Connected = d.state
                    && let Some((label, tip)) = encryption_label(d.encryption)
                {
                    let color = if label.starts_with('⚠') {
                        WARNING_TEXT
                    } else {
                        ui.visuals().weak_text_color()
                    };
                    ui.colored_label(color, label).on_hover_text(tip);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button("Remove")
                        .on_hover_text("Sign out, and drop it and its cameras from nvrlink")
                        .clicked()
                    {
                        *action = Some(Action::Remove(d.prefix.clone()));
                    }
                    let clicked = match d.state {
                        RowState::Connected => ui
                            .button("Sign out")
                            .on_hover_text("Disconnect this device and forget its saved password")
                            .clicked()
                            .then(|| Action::SignOut(d.prefix.clone())),
                        RowState::SigningIn => None,
                        RowState::Offline(_) => ui
                            .button("Reconnect")
                            .on_hover_text("Try signing in again")
                            .clicked()
                            .then(|| Action::SignIn(d.prefix.clone())),
                        RowState::SignedOut => ui
                            .button("Sign in")
                            .clicked()
                            .then(|| Action::SignIn(d.prefix.clone())),
                    };
                    if clicked.is_some() {
                        *action = clicked;
                    }
                });
            });
            if d.unencrypted_allowed {
                ui.indent(("exception", &d.prefix), |ui| {
                    ui.horizontal(|ui| {
                        ui.colored_label(WARNING_TEXT, "Unencrypted allowed")
                            .on_hover_text(
                                "You chose to connect this device (this address and port) without \
                             encryption when it refused it. Other devices still have to \
                             encrypt.",
                            );
                        if ui
                            .small_button("Remove exception")
                            .on_hover_text(
                                "Require encryption again. If it is connected without \
                                 encryption now, it is signed out (its saved password is \
                                 kept) and the next sign-in asks again.",
                            )
                            .clicked()
                        {
                            *action = Some(Action::ForgetUnencrypted(d.prefix.clone()));
                        }
                    });
                });
            }
        }
        ui.add_space(8.0);
        if ui
            .button("Add device…")
            .on_hover_text("Sign in to another NVR or camera; its cameras join the grid")
            .clicked()
        {
            *action = Some(Action::AddDevice);
        }
        help(
            ui,
            "Signing out of a device also deletes its password saved in your system keychain.",
        );
    });
}

fn video(ui: &mut egui::Ui, s: &mut Settings, cx: &Context, action: &mut Option<Action>) {
    title(ui, "Video");
    group(ui, |ui| {
        ui.label(RichText::new("Stream quality").size(14.0));
        ui.add_space(4.0);
        for r in Resolution::ALL {
            ui.radio_value(&mut s.video.resolution, r, r.label());
            ui.indent(r.label(), |ui| help(ui, r.help()));
        }
    });
    if !cx.cameras.is_empty() {
        group(ui, |ui| {
            ui.label(RichText::new("Each camera").size(14.0));
            help(
                ui,
                "Pin a camera to HD or SD whatever the setting above. The tile's right-click \
                 menu does the same.",
            );
            ui.add_space(4.0);
            camera_rows(ui, cx, |ui, cam| {
                ui.horizontal(|ui| {
                    for (label, pin, hint) in [
                        ("Default", None, "Follows the stream quality above"),
                        (
                            "HD",
                            Some(Pin::Hd),
                            "Always the full-resolution main stream",
                        ),
                        ("SD", Some(Pin::Sd), "Always the low-resolution sub stream"),
                    ] {
                        if ui
                            .radio(cam.pin == pin, label)
                            .on_hover_text(hint)
                            .clicked()
                            && cam.pin != pin
                        {
                            *action = Some(Action::Pin(cam.key.clone(), pin));
                        }
                    }
                });
            });
            if cx.cameras.iter().any(|c| c.pin.is_some()) {
                ui.add_space(6.0);
                if ui
                    .button("Set all to Default")
                    .on_hover_text("Let every camera follow the stream quality setting again")
                    .clicked()
                {
                    *action = Some(Action::ClearPins);
                }
            }
        });
    }
    group(ui, |ui| {
        ui.add_enabled_ui(!cx.hw_forced_off, |ui| {
            toggle(
                ui,
                &mut s.video.hw_decoding,
                "Hardware decoding",
                "Decode video on the graphics card (VA-API, VideoToolbox, D3D11). Turn off if \
                 video looks wrong; software decoding uses more CPU.",
            );
        });
        if cx.hw_forced_off {
            help(ui, "Turned off with --hw off for this session.");
        }
    });
}

/// Person, vehicle, animal and any-motion switches, in the kinds' colours.
fn kind_checkboxes(ui: &mut egui::Ui, kinds: &mut [bool; 4]) {
    for k in [Kind::Person, Kind::Vehicle, Kind::Animal, Kind::Motion] {
        let label = match k {
            Kind::Motion => "Any motion",
            k => k.label(),
        };
        ui.checkbox(&mut kinds[k.index()], RichText::new(label).color(k.color()));
    }
}

/// One row per camera: its name and model, then `add` for its settings.
fn camera_rows(ui: &mut egui::Ui, cx: &Context, mut add: impl FnMut(&mut egui::Ui, &Camera)) {
    for (i, cam) in cx.cameras.iter().enumerate() {
        if i > 0 {
            ui.separator();
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new(&cam.name).strong());
            if let Some(m) = &cam.model {
                ui.label(RichText::new(m).weak());
            }
        });
        ui.indent(("camera", &cam.key), |ui| add(ui, cam));
    }
}

/// The kinds switched on, for "Default (Person, Vehicle)".
fn kinds_summary(kinds: &[bool; 4]) -> String {
    let on: Vec<&str> = [Kind::Person, Kind::Vehicle, Kind::Animal, Kind::Motion]
        .into_iter()
        .filter(|k| kinds[k.index()])
        .map(|k| match k {
            Kind::Motion => "Any motion",
            k => k.label(),
        })
        .collect();
    if on.is_empty() {
        "nothing".into()
    } else {
        on.join(", ")
    }
}

fn display(ui: &mut egui::Ui, s: &mut Settings) {
    title(ui, "Display");
    group(ui, |ui| {
        toggle(
            ui,
            &mut s.display.tile_names,
            "Camera names on tiles",
            "Show each camera's name in the top-left corner of its tile.",
        );
        toggle(
            ui,
            &mut s.display.tile_info,
            "Stream details on tiles",
            "Codec, resolution, frame rate, decoder and bitrate at the bottom of each tile. \
             A warning for video that isn't encrypted is always shown. Each device's \
             encryption is listed in Settings → Devices.",
        );
    });
}

fn alerts(ui: &mut egui::Ui, s: &mut Settings, cx: &Context) {
    title(ui, "Alerts");
    let a = &mut s.alerts;
    group(ui, |ui| {
        toggle(
            ui,
            &mut a.enabled,
            "Alerts",
            "React when a camera detects something while nvrlink is open.",
        );
    });
    if !cx.alert_status.is_empty() {
        group(ui, |ui| {
            for line in &cx.alert_status {
                help(ui, line);
            }
        });
    }
    ui.add_enabled_ui(a.enabled, |ui| {
        group(ui, |ui| {
            ui.label(RichText::new("When something is detected").size(14.0));
            ui.add_space(4.0);
            toggle(
                ui,
                &mut a.highlight,
                "Highlight the tile",
                "The camera's tile flashes in the colour of what was seen.",
            );
            toggle(
                ui,
                &mut a.list,
                "Add to the alert list",
                "Open the list with the bell in the toolbar; click an alert to watch it.",
            );
            toggle(
                ui,
                &mut a.notify,
                "Desktop notification",
                "Shown by your system, also while nvrlink is in the background.",
            );
            toggle(ui, &mut a.sound, "Sound", "A short chime.");
            ui.add_enabled_ui(a.sound, |ui| {
                ui.indent("volume", |ui| {
                    ui.add(egui::Slider::new(&mut a.volume, 0.0..=1.0).text("Volume"));
                });
            });
        });
        group(ui, |ui| {
            ui.label(RichText::new("What to alert on").size(14.0));
            ui.add_space(4.0);
            kind_checkboxes(ui, &mut a.kinds);
            help(
                ui,
                "Plain motion includes trees, rain and headlights, so it is off by default.",
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("Repeat alerts for the same camera after");
                ui.add(
                    egui::DragValue::new(&mut a.cooldown_s)
                        .range(0..=600)
                        .suffix(" s"),
                );
            });
        });
        if !cx.cameras.is_empty() {
            group(ui, |ui| {
                ui.label(RichText::new("Each camera").size(14.0));
                help(
                    ui,
                    "Switch alerts off for a camera, or give it its own choice of what to \
                     alert on.",
                );
                ui.add_space(4.0);
                let default = format!("Default ({})", kinds_summary(&a.kinds));
                camera_rows(ui, cx, |ui, cam| {
                    let mut on = a.camera_on(&cam.key);
                    ui.horizontal_wrapped(|ui| {
                        if ui.checkbox(&mut on, "Alerts").changed() {
                            a.set_camera(&cam.key, on);
                        }
                        ui.add_enabled_ui(on, |ui| {
                            let own = a.has_own_kinds(&cam.key);
                            let mut want = own;
                            ui.radio_value(&mut want, false, &default)
                                .on_hover_text("What to alert on, above");
                            ui.radio_value(&mut want, true, "Its own choice");
                            if want != own {
                                a.set_own_kinds(&cam.key, want);
                            }
                        });
                    });
                    if on && let Some(kinds) = a.camera_kinds.get_mut(&cam.key) {
                        ui.horizontal_wrapped(|ui| kind_checkboxes(ui, kinds));
                    }
                });
            });
        }
    });
}

fn about(ui: &mut egui::Ui) {
    title(ui, "About");
    group(ui, |ui| {
        ui.label(
            RichText::new(format!("nvrlink {}", env!("CARGO_PKG_VERSION")))
                .size(16.0)
                .strong()
                .color(ACCENT),
        );
        ui.label("A fast, native viewer for Reolink NVRs and cameras.");
        ui.add_space(6.0);
        ui.hyperlink_to(
            "Source code and releases",
            "https://github.com/mruiz42/nvrlink",
        );
        ui.add_space(6.0);
        help(
            ui,
            "Unofficial: not affiliated with or endorsed by Reolink. \"Reolink\" is a \
             trademark of its owner and is used only to describe compatibility.",
        );
    });
    group(ui, |ui| {
        ui.label(RichText::new("Licences").size(14.0));
        help(
            ui,
            "nvrlink is free software under the GNU Affero General Public License v3.0 or \
             later. The protocol implementation comes from neolink via bairelay (AGPL-3.0). \
             Release builds include FFmpeg (LGPL 2.1 or later). See NOTICE.md for details.",
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use bc::bc_protocol::Encryption as E;

    #[test]
    fn only_full_aes_gets_the_lock() {
        let label = |e| encryption_label(Some(e)).map(|(l, _)| l);
        assert_eq!(label(E::FullAes), Some("🔒 Encrypted"));
        assert_eq!(label(E::Aes), Some("⚠ Video not encrypted"));
        for e in [E::None, E::BcEncrypt, E::Unknown] {
            assert_eq!(label(e), Some("⚠ Not encrypted"), "{e:?}");
        }
        for e in [E::Aes, E::None, E::BcEncrypt, E::Unknown] {
            let (l, tip) = encryption_label(Some(e)).unwrap();
            assert!(!l.contains('🔒') && !tip.is_empty(), "{e:?}");
        }
        assert_eq!(encryption_label(None), None);
    }
}
