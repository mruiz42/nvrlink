//! The full-screen Settings page: a section list on the left, the section on the right.
//! Changes apply immediately; the app saves them with the window state.

use eframe::egui::{self, Color32, RichText, vec2};

use crate::layout::Pin;
use crate::playback::Kind;
use crate::settings::{Resolution, Settings};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Section {
    #[default]
    Account,
    Video,
    Cameras,
    Display,
    Alerts,
    About,
}

impl Section {
    /// From a `--open-settings` name.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "account" => Section::Account,
            "video" => Section::Video,
            "cameras" => Section::Cameras,
            "display" => Section::Display,
            "alerts" => Section::Alerts,
            "about" => Section::About,
            _ => return None,
        })
    }

    const ALL: [Section; 6] = [
        Section::Account,
        Section::Video,
        Section::Cameras,
        Section::Display,
        Section::Alerts,
        Section::About,
    ];
    fn label(self) -> &'static str {
        match self {
            Section::Account => "Account",
            Section::Video => "Video",
            Section::Cameras => "Cameras",
            Section::Display => "Display",
            Section::Alerts => "Alerts",
            Section::About => "About",
        }
    }
}

/// What the page needs to know about the app.
pub struct Context<'a> {
    /// "user @ host:port", when signed in to a device.
    pub account: Option<String>,
    /// The device's cameras, for the Cameras section.
    pub cameras: &'a [Camera],
    /// Hardware decoding was turned off on the command line (`--hw off`).
    pub hw_forced_off: bool,
    /// Where alerts come from, and any notification / sound problems.
    pub alert_status: Vec<String>,
    /// Cameras pinned to HD or SD from their tile menu: (name, "HD" / "SD").
    pub pins: Vec<(String, &'static str)>,
}

/// One camera as the Cameras section shows it.
pub struct Camera {
    pub key: String,
    pub name: String,
    pub model: Option<String>,
    /// Its HD/SD pin (the same as the tile menu's), if any.
    pub pin: Option<Pin>,
}

pub enum Action {
    Close,
    SignOut,
    /// Drop every camera's HD/SD pin, so all follow the Stream quality setting.
    ClearPins,
    /// Pin a camera to HD or SD, or (`None`) let it follow the Stream quality setting.
    Pin(String, Option<Pin>),
}

const ACCENT: Color32 = Color32::from_rgb(64, 156, 255);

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
                        Section::Cameras => cameras(ui, s, cx, &mut action),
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
    title(ui, "Account");
    group(ui, |ui| match &cx.account {
        Some(a) => {
            ui.label("Signed in as");
            ui.label(RichText::new(a).monospace().size(14.0));
            ui.add_space(8.0);
            if ui
                .button("Sign out")
                .on_hover_text("Disconnect, forget any saved password, and return to sign-in")
                .clicked()
            {
                *action = Some(Action::SignOut);
            }
            help(
                ui,
                "Signing out also deletes the password saved in your system keychain.",
            );
        }
        None => {
            ui.label("Not signed in to a device (showing recordings from files).");
        }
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
        ui.add_space(4.0);
        help(
            ui,
            "Pin a camera to HD or SD under Cameras, or from its tile's right-click menu.",
        );
    });
    group(ui, |ui| {
        ui.label(RichText::new("Pinned cameras").size(14.0));
        ui.add_space(4.0);
        if cx.pins.is_empty() {
            help(ui, "None: every camera follows the stream quality setting.");
        } else {
            for (name, pin) in &cx.pins {
                ui.label(format!("{name}: always {pin}"));
            }
            ui.add_space(4.0);
            if ui
                .button("Clear pins")
                .on_hover_text("Let every camera follow the stream quality setting again")
                .clicked()
            {
                *action = Some(Action::ClearPins);
            }
        }
    });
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

fn cameras(ui: &mut egui::Ui, s: &mut Settings, cx: &Context, action: &mut Option<Action>) {
    title(ui, "Cameras");
    if cx.cameras.is_empty() {
        group(ui, |ui| {
            help(
                ui,
                "Not signed in to a device (showing recordings from files).",
            );
        });
        return;
    }
    let a = &mut s.alerts;
    for cam in cx.cameras {
        group(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&cam.name).size(15.0).strong());
                if let Some(m) = &cam.model {
                    ui.label(RichText::new(m).weak());
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("Quality");
                ui.add_space(6.0);
                for (label, pin, hint) in [
                    ("Default", None, "Follows Stream quality under Video"),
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
            ui.add_space(4.0);
            let mut on = a.camera_on(&cam.key);
            ui.add_enabled_ui(a.enabled, |ui| {
                if ui.checkbox(&mut on, "Alerts").changed() {
                    a.set_camera(&cam.key, on);
                }
                ui.add_enabled_ui(on, |ui| {
                    ui.indent(("kinds", &cam.key), |ui| {
                        let own = a.has_own_kinds(&cam.key);
                        let mut want = own;
                        ui.horizontal(|ui| {
                            ui.radio_value(&mut want, false, "Same as all cameras");
                            ui.radio_value(&mut want, true, "Its own choice");
                        });
                        if want != own {
                            a.set_own_kinds(&cam.key, want);
                        }
                        if let Some(kinds) = a.camera_kinds.get_mut(&cam.key) {
                            ui.horizontal_wrapped(|ui| kind_checkboxes(ui, kinds));
                        }
                    });
                });
            });
        });
    }
    if !s.alerts.enabled {
        help(
            ui,
            "Alerts are off for every camera. Turn them on under Alerts.",
        );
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
            "Codec, resolution, frame rate, decoder, bitrate and encryption at the bottom of \
             each tile. A warning for unencrypted connections is always shown.",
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
            ui.label(RichText::new("What to alert on (all cameras)").size(14.0));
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
            help(
                ui,
                "Switch alerts off for a camera, or give it its own choice of what to alert \
                 on, under Cameras.",
            );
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
