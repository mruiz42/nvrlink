//! The full-screen Settings page: a section list on the left, the section on the right.
//! Changes apply immediately; the app saves them with the window state.

use std::time::Duration;

use eframe::egui::{self, Color32, RichText, vec2};

use detect::{MODELS, ModelSpec};

use crate::alerts::AiCaps;
use crate::app::ERROR_TEXT;
use crate::changelog;
use crate::layout::Pin;
use crate::model::{LoadStatus, ModelState};
use crate::playback::Kind;
use crate::settings::{
    ControlMode, Controls, LabelSource, Labels, Mode, Resolution, Sensitivity, Settings,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Section {
    #[default]
    Account,
    Cameras,
    Video,
    Display,
    Alerts,
    Labels,
    WhatsNew,
    About,
}

impl Section {
    /// From a `--open-settings` name.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "account" | "devices" => Section::Account,
            "cameras" => Section::Cameras,
            "video" => Section::Video,
            "display" => Section::Display,
            "alerts" => Section::Alerts,
            "labels" | "ai" => Section::Labels,
            "whats-new" | "changelog" => Section::WhatsNew,
            "about" => Section::About,
            _ => return None,
        })
    }

    const ALL: [Section; 8] = [
        Section::Account,
        Section::Cameras,
        Section::Video,
        Section::Display,
        Section::Alerts,
        Section::Labels,
        Section::WhatsNew,
        Section::About,
    ];
    fn label(self) -> &'static str {
        match self {
            Section::Account => "Devices",
            Section::Cameras => "Cameras",
            Section::Video => "Video",
            Section::Display => "Display",
            Section::Alerts => "Alerts",
            Section::Labels => "AI labels",
            Section::WhatsNew => "What's new",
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
    /// The AI-label models and the latest "Load model file…".
    pub models: ModelsView,
    /// What each camera last reported about PTZ and talk, by camera key.
    pub detected: &'a std::collections::HashMap<String, Detected>,
    /// The cameras set to "Always watch", with what each costs in cores (0.05 = 5 %), or
    /// why it isn't watched now.
    pub watched: Vec<(String, Result<f32, &'static str>)>,
    /// How many more there are on devices that aren't signed in.
    pub watched_elsewhere: usize,
    /// The event clips on this computer.
    pub event_clips: crate::event_clips::Usage,
}

/// What a camera last said it can do (None: not asked yet).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Detected {
    pub ptz: Option<bool>,
    pub talk: Option<bool>,
}

/// What Settings → AI labels shows about the model store.
pub struct ModelsView {
    /// One per catalog entry, in catalog order.
    pub rows: Vec<ModelRow>,
    /// Outcome of the latest "Load model file…".
    pub load: LoadStatus,
    /// `(received, total)` bytes while a picked file is being checked and copied.
    pub load_progress: Option<(u64, u64)>,
    /// A download, copy or check is running: the buttons that start one are off.
    pub busy: bool,
    /// How long the loaded detector takes per frame, once it has run (the warm-up).
    pub ms_per_frame: Option<u32>,
}

pub struct ModelRow {
    pub spec: &'static ModelSpec,
    pub state: ModelState,
}

/// A model operation the user asked for; the app runs it on its `ModelManager`.
pub enum ModelOp {
    /// Download this model (the only internet request nvrlink makes).
    Download(&'static ModelSpec),
    /// Stop the running download or file load.
    Cancel,
    Remove(&'static ModelSpec),
    /// Pick a model file and add it to the store.
    LoadFile,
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
    /// Its disks or card (connected devices only).
    pub storage: Option<crate::storage::Reading>,
    /// How restarting it went, if that was asked for.
    pub restart: Option<crate::restart::Outcome>,
    /// Its clock (connected devices only).
    pub clock: Option<crate::device_clock::Reading>,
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
    /// Whether it has the recorder's own people / vehicle / animal detection.
    pub ai: AiCaps,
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
    /// Restart a device (key prefix).
    Restart(String),
    /// Show a device's users, or stop showing them (key prefix).
    Users(String),
    /// Ask the device for its users again (key prefix).
    ReadUsers(String),
    /// Delete the named user of a device (key prefix).
    DeleteUser(String, String),
    /// Add the user, or change the password, that the form is filled in for.
    SendUserForm,
    /// Read a device's disks again (key prefix).
    ReadStorage(String),
    /// Read a device's clock again (key prefix).
    ReadClock(String),
    /// Set a device's clock (key prefix), with its jump if that is to be asked about first.
    SetClock(String, Option<crate::device_clock::Jump>),
    /// Drop the device's encryption exception (key prefix).
    ForgetUnencrypted(String),
    /// Delete the event clips on this computer.
    ClearEventClips,
    /// Drop every camera's HD/SD pin, so all follow the Stream quality setting.
    ClearPins,
    /// Pin a camera to HD or SD, or (`None`) let it follow the Stream quality setting.
    Pin(String, Option<Pin>),
    /// A model download, removal or file load in AI labels.
    Model(ModelOp),
}

const ACCENT: Color32 = Color32::from_rgb(64, 156, 255);
/// The tiles' "not encrypted" orange.
pub(crate) const WARNING_TEXT: Color32 = Color32::from_rgb(255, 180, 90);

pub fn show(
    ui: &mut egui::Ui,
    section: &mut Section,
    s: &mut Settings,
    cx: &Context,
    camera_view: &mut crate::camera_settings_ui::View,
    camera_settings: Option<&mut crate::camera_settings::CameraSettings>,
    users: &mut crate::users::Users,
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
                        Section::Account => account(ui, &mut s.controls, cx, users, &mut action),
                        Section::Cameras => crate::camera_settings_ui::show(
                            ui,
                            camera_view,
                            cx.cameras,
                            camera_settings,
                        ),
                        Section::Video => video(ui, s, cx, &mut action),
                        Section::Display => display(ui, s),
                        Section::Alerts => alerts(ui, s, cx),
                        Section::Labels => labels(ui, &mut s.labels, cx, &mut action),
                        Section::WhatsNew => whats_new(ui),
                        Section::About => about(ui),
                    }
                });
            });
    });
    action
}

pub(crate) fn title(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(18.0).strong());
    ui.add_space(6.0);
}

pub(crate) fn help(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).weak().size(12.5));
}

pub(crate) fn group(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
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

fn account(
    ui: &mut egui::Ui,
    controls: &mut Controls,
    cx: &Context,
    users: &mut crate::users::Users,
    action: &mut Option<Action>,
) {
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
                    if let RowState::Connected = d.state {
                        restart_button(ui, d, action);
                        if ui
                            .button("Users…")
                            .on_hover_text("Who can sign in to this device")
                            .clicked()
                        {
                            *action = Some(Action::Users(d.prefix.clone()));
                        }
                    }
                });
            });
            if let Some(reading) = &d.clock {
                device_clock(ui, &d.prefix, reading, action);
            }
            if let Some(reading) = &d.storage
                && storage(ui, &d.prefix, reading)
            {
                *action = Some(Action::ReadStorage(d.prefix.clone()));
            }
            crate::users_ui::show(ui, users, &d.prefix, d.encryption, action);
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
    if !cx.cameras.is_empty() {
        control_overrides(ui, controls, cx);
    }
}

/// The Restart button of a connected device, and how the last restart went.
fn restart_button(ui: &mut egui::Ui, d: &DeviceRow, action: &mut Option<Action>) {
    use crate::restart::{Outcome, TAKES};
    match &d.restart {
        Some(Outcome::Sending) => {
            ui.spinner();
            return;
        }
        Some(Outcome::Restarting(at)) => {
            ui.weak("restarting…");
            ui.ctx()
                .request_repaint_after(TAKES.saturating_sub(at.elapsed()));
            return;
        }
        Some(Outcome::Failed(_)) | None => {}
    }
    if ui
        .button("Restart…")
        .on_hover_text("Restart the device itself (asks first)")
        .clicked()
    {
        *action = Some(Action::Restart(d.prefix.clone()));
    }
    if let Some(Outcome::Failed(why)) = &d.restart {
        ui.colored_label(ERROR_TEXT, "Not restarted")
            .on_hover_text(why);
    }
}

/// A device's clock, under its row, running.
fn device_clock(
    ui: &mut egui::Ui,
    prefix: &str,
    reading: &crate::device_clock::Reading,
    action: &mut Option<Action>,
) {
    let again = |ui: &mut egui::Ui, action: &mut Option<Action>| {
        if ui
            .small_button("⟳")
            .on_hover_text("Read the clock again")
            .clicked()
        {
            *action = Some(Action::ReadClock(prefix.to_owned()));
        }
    };
    ui.indent(("clock", prefix), |ui| {
        ui.horizontal_wrapped(|ui| {
            let Some(c) = &reading.clock else {
                match &reading.failed {
                    Some(why) => {
                        ui.weak("Clock: the device doesn't say").on_hover_text(why);
                        again(ui, action);
                    }
                    None => {
                        ui.weak("Clock: reading…");
                    }
                }
                return;
            };
            // It shows seconds.
            ui.ctx().request_repaint_after(Duration::from_millis(250));
            let zone = match c.computer_zone() {
                Some(here) => format!("{}, here {here}", c.zone_text()),
                None => c.zone_text(),
            };
            ui.weak(format!("Clock: {} ({zone})", c.text()))
                .on_hover_text("The time the device writes into the picture and its recordings");
            again(ui, action);
            if let Some(off) = c.off_by() {
                ui.colored_label(WARNING_TEXT, format!("⚠ {off}"))
                    .on_hover_text("Compared with this computer's clock, zones taken into account");
            }
            if let Some(zone) = c.wrong_zone() {
                ui.colored_label(WARNING_TEXT, format!("⚠ its zone is set to {zone}"))
                    .on_hover_text(
                        "It shows the time here, but not the time of the zone set in it. nvrlink \
                         goes by what it shows. You can change the zone in Reolink's app.",
                    );
            }
            if reading.busy {
                ui.spinner();
                return;
            }
            let button = egui::Button::new("Set to this computer's time").small();
            let clicked = ui
                .add_enabled(!c.view_only, button)
                .on_hover_text(
                    "Sets only the clock. The device keeps its own zone, so it shows the right \
                     time there.",
                )
                .on_disabled_hover_text("The user you are signed in as may not change it")
                .clicked();
            if clicked {
                *action = Some(Action::SetClock(prefix.to_owned(), c.big_jump()));
            }
            if let Some(why) = &reading.failed {
                ui.colored_label(ERROR_TEXT, "Not set").on_hover_text(why);
            }
        });
    });
}

/// A device's disks, under its row. True when they are to be read again.
fn storage(ui: &mut egui::Ui, prefix: &str, reading: &crate::storage::Reading) -> bool {
    use crate::storage::Reading;
    let again = |ui: &mut egui::Ui| {
        ui.small_button("⟳")
            .on_hover_text("Read the storage again")
            .clicked()
    };
    ui.indent(("storage", prefix), |ui| match reading {
        Reading::Waiting => {
            ui.weak("Storage: reading…");
            false
        }
        Reading::Failed(why) => {
            ui.horizontal(|ui| {
                ui.weak("Storage: the device doesn't say")
                    .on_hover_text(why);
                again(ui)
            })
            .inner
        }
        Reading::Is(disks) if disks.is_empty() => {
            ui.horizontal(|ui| {
                ui.colored_label(WARNING_TEXT, "⚠ It lists no disk or card to record on");
                again(ui)
            })
            .inner
        }
        Reading::Is(disks) => {
            let mut clicked = false;
            for (i, (d, name)) in disks.iter().zip(crate::storage::names(disks)).enumerate() {
                ui.horizontal(|ui| {
                    ui.weak(format!("{name}: {}", d.space())).on_hover_text(
                        "A full one is normal when the device records over its oldest footage.",
                    );
                    if let Some(p) = d.problem() {
                        ui.colored_label(WARNING_TEXT, format!("⚠ {p}"));
                    }
                    if i == 0 {
                        clicked = again(ui);
                    }
                });
            }
            clicked
        }
    })
    .inner
}

/// Settings → Devices → Controls: per camera, whether the PTZ pad and the mic button show.
fn control_overrides(ui: &mut egui::Ui, controls: &mut Controls, cx: &Context) {
    group(ui, |ui| {
        ui.label(RichText::new("Controls").size(14.0));
        help(
            ui,
            "Auto shows the pan/tilt pad and the microphone button only where the camera \
             says it can. If that is wrong for a camera, show or hide them here.",
        );
        ui.add_space(4.0);
        camera_rows(ui, cx, |ui, cam| {
            let seen = cx.detected.get(&cam.key).copied().unwrap_or_default();
            ui.horizontal_wrapped(|ui| {
                ui.label("Pan/tilt");
                let mode = controls.ptz_for(&cam.key);
                if let Some(m) = mode_combo(ui, ("ptz-mode", &cam.key), mode, seen.ptz, "PTZ") {
                    controls.set_ptz(&cam.key, m);
                }
                ui.add_space(12.0);
                ui.label("Talk");
                let mode = controls.talk_for(&cam.key);
                if let Some(m) = mode_combo(ui, ("talk-mode", &cam.key), mode, seen.talk, "") {
                    controls.set_talk(&cam.key, m);
                }
            });
        });
    });
}

/// A ControlMode drop-down; the new choice when one was clicked. `seen`: what the camera
/// said last time it was asked (None: never asked), shown in Auto's text.
fn mode_combo(
    ui: &mut egui::Ui,
    id: impl std::hash::Hash + std::fmt::Debug,
    mode: ControlMode,
    seen: Option<bool>,
    what: &str,
) -> Option<ControlMode> {
    let mut picked = None;
    egui::ComboBox::from_id_salt(id)
        .selected_text(control_mode_label(mode, seen, what))
        .show_ui(ui, |ui| {
            for m in [ControlMode::Auto, ControlMode::Show, ControlMode::Hide] {
                if ui
                    .selectable_label(mode == m, control_mode_label(m, seen, what))
                    .on_hover_text(control_mode_help(m))
                    .clicked()
                {
                    picked = Some(m);
                }
            }
        });
    picked
}

/// A mode's menu text. Auto says what the camera last reported: `what` is "PTZ" for the
/// pan/tilt pad ("Auto (PTZ)" / "Auto (no PTZ)"), empty for talk ("Auto (talks)" /
/// "Auto (no talk)").
fn control_mode_label(mode: ControlMode, seen: Option<bool>, what: &str) -> String {
    match (mode, seen) {
        (ControlMode::Show, _) => "Always show".into(),
        (ControlMode::Hide, _) => "Never show".into(),
        (ControlMode::Auto, None) => "Auto (not checked yet)".into(),
        (ControlMode::Auto, Some(yes)) if what.is_empty() => if yes {
            "Auto (talks)"
        } else {
            "Auto (no talk)"
        }
        .into(),
        (ControlMode::Auto, Some(true)) => format!("Auto ({what})"),
        (ControlMode::Auto, Some(false)) => format!("Auto (no {what})"),
    }
}

fn control_mode_help(m: ControlMode) -> &'static str {
    match m {
        ControlMode::Auto => "Shown when the camera says it can",
        ControlMode::Show => "Always shown, even if the camera says it can't",
        ControlMode::Hide => "Never shown; the camera isn't asked",
    }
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
    event_clips(ui, &mut s.event_clips, &cx.event_clips, action);
}

/// Keeping event clips on this computer: the switch, how much, where, and deleting them.
fn event_clips(
    ui: &mut egui::Ui,
    s: &mut crate::settings::EventClips,
    usage: &crate::event_clips::Usage,
    action: &mut Option<Action>,
) {
    title(ui, "Event clips on this computer");
    group(ui, |ui| {
        toggle(
            ui,
            &mut s.on,
            "Keep event clips on this computer",
            "While you look at a day in playback, its events are downloaded from the recorder in \
             the background, with a few seconds before and after. Picking one then plays it at \
             once.",
        );
        help(
            ui,
            "The clips are camera footage with sound. They are not encrypted: anyone who can \
             open your files on this computer can watch them, without the recorder's password.",
        );
        if let Some(dir) = &usage.dir {
            help(ui, &format!("Folder: {}", dir.display()));
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Use at most");
            egui::ComboBox::from_id_salt("event_clips_size")
                .selected_text(format!("{} GB", s.size_gb))
                .show_ui(ui, |ui| {
                    for gb in crate::event_clips::SIZES {
                        ui.selectable_value(&mut s.size_gb, gb, format!("{gb} GB"));
                    }
                });
        });
        help(
            ui,
            "When it is full, the clips not watched for longest are deleted first. Removing a \
             device deletes its clips.",
        );
        ui.horizontal(|ui| {
            if usage.failed {
                ui.label("This folder can't be used, so no clips are kept.");
                return;
            }
            ui.label(event_clips_text(usage));
            let clear = ui.add_enabled(usage.clips > 0, egui::Button::new("Clear…"));
            if clear.clicked() {
                *action = Some(Action::ClearEventClips);
            }
        });
        if !s.on && usage.clips > 0 {
            help(ui, "These stay until you clear them.");
        }
    });
}

/// How much the event clips take.
fn event_clips_text(u: &crate::event_clips::Usage) -> String {
    if u.clips == 0 {
        return "No clips kept".into();
    }
    let size = if u.bytes >= 1_000_000_000 {
        format!("{:.1} GB", u.bytes as f64 / 1e9)
    } else {
        format!("{} MB", u.bytes.div_ceil(1_000_000))
    };
    let s = if u.clips == 1 { "" } else { "s" };
    format!("{} clip{s}, {size}", u.clips)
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
    let labels = &mut s.labels;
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
                     alert on and where its labels come from.",
                );
                if !labels.enabled {
                    help(
                        ui,
                        "nvrlink's own labels are off (Settings → AI labels): until they are on \
                         every camera uses its own.",
                    );
                }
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
                    ui.add_enabled_ui(on, |ui| camera_labels(ui, labels, cam));
                });
            });
        }
    });
}

/// The short notes built into the app: this version open, the others folded.
fn whats_new(ui: &mut egui::Ui) {
    title(ui, "What's new");
    help(ui, "What changed in each version of nvrlink, newest first.");
    ui.add_space(6.0);
    let running = env!("CARGO_PKG_VERSION");
    let releases = &*changelog::RELEASES;
    // Open this version's notes and anything listed above them: a build from main (such as
    // the AUR's nvrlink-git) already has the "unreleased" changes. Unknown version: newest.
    let open = releases
        .iter()
        .position(|r| r.version == running)
        .unwrap_or(0);
    for (i, r) in releases.iter().enumerate() {
        let mut head = RichText::new(match &r.when {
            Some(when) => format!("{}  ·  {when}", r.version),
            None => r.version.clone(),
        })
        .size(15.0)
        .strong();
        if r.version == running {
            head = head.color(ACCENT);
        }
        let header = egui::CollapsingHeader::new(head)
            .id_salt(("whats-new", &r.version))
            .default_open(i <= open)
            .show(ui, |ui| changelog::show_release(ui, r));
        if r.version == running {
            header
                .header_response
                .on_hover_text("The version you're running");
        }
        ui.add_space(4.0);
    }
    ui.add_space(6.0);
    ui.hyperlink_to(
        "Full changelog",
        "https://github.com/mruiz42/nvrlink/blob/main/CHANGELOG.md",
    );
    ui.hyperlink_to(
        "All releases and downloads",
        "https://github.com/mruiz42/nvrlink/releases",
    );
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
             Release builds include FFmpeg (LGPL 2.1 or later). Optional AI labels use YOLOX \
             (Apache-2.0), trained on COCO (CC BY 4.0). See NOTICE.md for details.",
        );
    });
}

/// The per-camera "Labels from" and optional sensitivity rows (under Alerts → Each camera).
fn camera_labels(ui: &mut egui::Ui, l: &mut Labels, cam: &Camera) {
    let choice = l.source_for(&cam.key);
    // Either and Both mean nothing without camera labels to add to or check.
    let choices: &[LabelSource] = if cam.ai == AiCaps::NoAi {
        &[
            LabelSource::Automatic,
            LabelSource::Camera,
            LabelSource::Nvrlink,
        ]
    } else {
        &[
            LabelSource::Automatic,
            LabelSource::Camera,
            LabelSource::Nvrlink,
            LabelSource::Either,
            LabelSource::Both,
        ]
    };
    ui.horizontal_wrapped(|ui| {
        ui.label("Labels from");
        egui::ComboBox::from_id_salt(("labels-from", &cam.key))
            .selected_text(source_label(choice, cam.ai))
            .show_ui(ui, |ui| {
                for &c in choices {
                    if ui
                        .selectable_label(choice == c, source_label(c, cam.ai))
                        .on_hover_text(source_help(c))
                        .clicked()
                    {
                        l.set_source(&cam.key, c);
                    }
                }
            });
    });
    // Sensitivity matters only where nvrlink's labels are used.
    if l.effective_source(&cam.key, cam.ai, true) != Mode::Camera {
        let own = l.camera_sensitivity.get(&cam.key).copied();
        let default = format!("Default ({})", sensitivity_label(l.sensitivity));
        ui.horizontal_wrapped(|ui| {
            ui.label("Sensitivity");
            egui::ComboBox::from_id_salt(("labels-sens", &cam.key))
                .selected_text(own.map_or(default.clone(), |s| sensitivity_label(s).to_owned()))
                .show_ui(ui, |ui| {
                    if ui.selectable_label(own.is_none(), &default).clicked() {
                        l.set_camera_sensitivity(&cam.key, None);
                    }
                    for s in SENSITIVITIES {
                        if ui
                            .selectable_label(own == Some(s), sensitivity_label(s))
                            .clicked()
                        {
                            l.set_camera_sensitivity(&cam.key, Some(s));
                        }
                    }
                });
        });
    }
}

/// A source's menu text. Automatic says what it resolves to for this camera.
fn source_label(c: LabelSource, ai: AiCaps) -> String {
    match c {
        LabelSource::Automatic => format!(
            "Automatic ({})",
            match ai {
                AiCaps::NoAi => "nvrlink, no built-in AI",
                AiCaps::HasAi => "camera, has built-in AI",
                AiCaps::Unknown => "camera",
            }
        ),
        LabelSource::Camera if ai == AiCaps::NoAi => "Camera (motion only)".into(),
        LabelSource::Camera => "Camera".into(),
        LabelSource::Nvrlink => "nvrlink".into(),
        LabelSource::Either => "Camera + nvrlink".into(),
        LabelSource::Both => "Camera, checked by nvrlink".into(),
    }
}

fn source_help(c: LabelSource) -> &'static str {
    match c {
        LabelSource::Automatic => {
            "nvrlink's labels for a camera without built-in AI, the camera's own otherwise"
        }
        LabelSource::Camera => "Only what the camera's own AI says",
        LabelSource::Nvrlink => "Only what nvrlink finds in the video",
        LabelSource::Either => "What the camera says, plus anything nvrlink adds",
        LabelSource::Both => {
            "A camera label alerts only if nvrlink also finds it (fewer false alarms)"
        }
    }
}

const SENSITIVITIES: [Sensitivity; 3] = [Sensitivity::Low, Sensitivity::Normal, Sensitivity::High];

fn sensitivity_label(s: Sensitivity) -> &'static str {
    match s {
        Sensitivity::Low => "Low",
        Sensitivity::Normal => "Normal",
        Sensitivity::High => "High",
    }
}

/// A model's download size in decimal MB, as file managers show it ("36 MB", "~101 MB").
fn size_text(bytes: u64) -> String {
    let mb = (bytes + 500_000) / 1_000_000;
    if mb >= 90 {
        format!("~{mb} MB")
    } else {
        format!("{mb} MB")
    }
}

/// The plain trade-off between the two models.
fn model_help(spec: &ModelSpec) -> &'static str {
    match spec.id {
        "accurate" => {
            "Slower and uses more memory, but better at night and at spotting small or \
             far-away people, vehicles and animals."
        }
        _ => "Fast and light; fine for most views. May miss small or far-away objects at night.",
    }
}

fn percent(received: u64, total: u64) -> u64 {
    (received.min(total) * 100).checked_div(total).unwrap_or(0)
}

fn labels(ui: &mut egui::Ui, l: &mut Labels, cx: &Context, action: &mut Option<Action>) {
    let m = &cx.models;
    title(ui, "AI labels");
    let chosen = detect::find(&l.model).unwrap_or(&MODELS[0]);
    let chosen_state = m
        .rows
        .iter()
        .find(|r| r.spec.id == chosen.id)
        .map_or(ModelState::NotDownloaded, |r| r.state.clone());
    let ready = chosen_state == ModelState::Ready;

    group(ui, |ui| {
        // Off until a model is Ready; a model that went away can still be switched off.
        ui.add_enabled_ui(ready || l.enabled, |ui| {
            toggle(
                ui,
                &mut l.enabled,
                "Label motion with nvrlink's detector",
                "nvrlink looks at the video around each motion alert and says whether it saw \
                 a person, a vehicle or an animal, on this computer. Cameras without built-in \
                 AI get person / vehicle / animal alerts this way.",
            );
        });
        if !ready && !l.enabled {
            help(ui, "Download a model below to turn this on.");
        }
    });

    group(ui, |ui| {
        ui.label(RichText::new("Model").size(14.0));
        ui.add_space(4.0);
        for row in &m.rows {
            let spec = row.spec;
            let default = if spec.id == MODELS[0].id {
                ", default"
            } else {
                ""
            };
            ui.radio_value(
                &mut l.model,
                spec.id.to_owned(),
                format!("{} ({}{default})", spec.label, size_text(spec.bytes)),
            );
            ui.indent(("model", spec.id), |ui| {
                help(ui, model_help(spec));
                model_controls(ui, row, m, action);
            });
            ui.add_space(4.0);
        }
        ui.separator();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!m.busy, egui::Button::new("Load model file…"))
                .on_hover_text("Add a model file you already have; nvrlink checks it first")
                .clicked()
            {
                *action = Some(Action::Model(ModelOp::LoadFile));
            }
            match (&m.load, m.load_progress) {
                (LoadStatus::Working, Some((got, total))) if total > 0 => {
                    ui.weak(format!("Checking the file… {}%", percent(got, total)));
                    if ui.small_button("Cancel").clicked() {
                        *action = Some(Action::Model(ModelOp::Cancel));
                    }
                }
                (LoadStatus::Working, _) => {
                    ui.weak("Checking the file…");
                }
                (LoadStatus::Failed(why), _) => {
                    ui.colored_label(ERROR_TEXT, why);
                }
                (LoadStatus::Done(spec), _) => {
                    ui.weak(format!("Added the {} model.", spec.label));
                }
                (LoadStatus::Idle, _) => {}
            }
        });
        help(
            ui,
            "For computers without internet: get the file from the nvrlink releases page or \
             the YOLOX project on another computer. nvrlink checks it before using it.",
        );
    });

    group(ui, |ui| {
        ui.label(RichText::new("Sensitivity").size(14.0));
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            for s in SENSITIVITIES {
                ui.radio_value(&mut l.sensitivity, s, sensitivity_label(s));
            }
        });
        help(
            ui,
            "Low reports only clear, well-lit objects. High also reports small, far or dim \
             ones, and more false alarms. A camera can have its own under Alerts.",
        );
    });

    group(ui, |ui| {
        ui.label(RichText::new("Always watch").size(14.0));
        if cx.watched.is_empty() && cx.watched_elsewhere == 0 {
            help(
                ui,
                "No camera is watched. Turn it on per camera in the Tune AI tab of the \
                 right panel, for cameras whose own motion detection misses things.",
            );
        } else {
            let costs: Vec<f32> = cx.watched.iter().filter_map(|(_, c)| c.ok()).collect();
            ui.label(match costs.len() {
                0 => "No camera is watched now".to_owned(),
                n => format!(
                    "{n} camera{} watched now, {} of one core",
                    if n == 1 { "" } else { "s" },
                    crate::tune_ui::percent_of_core(costs.iter().sum())
                ),
            });
            for (name, cost) in &cx.watched {
                let what = match cost {
                    Ok(cpu) => crate::tune_ui::percent_of_core(*cpu),
                    Err(why) => format!("not watched, {why}"),
                };
                help(ui, &format!("{name}: {what}"));
            }
            if cx.watched_elsewhere > 0 {
                let n = cx.watched_elsewhere;
                help(ui, &format!("{n} more on devices that aren't signed in"));
            }
            help(
                ui,
                "Watching a camera that isn't on screen opens one more sub-stream on its \
                 recorder. A camera already shown costs only the comparison.",
            );
        }
    });

    group(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label("CPU threads for the detector");
            let auto = detect::auto_threads();
            // (A higher number in a hand-edited file is used as the most there is.)
            let mut threads = l.threads.min(crate::settings::MAX_THREADS);
            let text = match threads {
                0 => format!("Auto ({auto})"),
                n => n.to_string(),
            };
            egui::ComboBox::from_id_salt("detector-threads")
                .selected_text(text)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut threads, 0, format!("Auto ({auto})"));
                    for n in 1..=crate::settings::MAX_THREADS {
                        ui.selectable_value(&mut threads, n, n.to_string());
                    }
                });
            l.threads = threads;
        });
        help(
            ui,
            "More threads make each check faster and use more of the processor while it \
             runs. Auto uses half the cores, at most 4. The speed shows as ms per frame \
             next to the model above.",
        );
    });

    group(ui, |ui| {
        toggle(
            ui,
            &mut l.pre_event,
            "Look at the moments before an alert",
            "Keeps the last second or so of each camera that uses nvrlink's labels, so a \
             check can see what came into view before the alert. Uses a little memory.",
        );
        toggle(
            ui,
            &mut l.hd_crops,
            "Look closer at small moving objects",
            "Also checks crops of small moving areas at the video's own resolution, which \
             finds far-away people and cars. A bit more work per check.",
        );
        toggle(
            ui,
            &mut l.log_checks,
            "Write every check to the log file",
            "One line per check and one per picture with boxes, so a verdict can be explained \
             afterwards. Starts with \"check cam=\".",
        );
        toggle(
            ui,
            &mut l.show_boxes,
            "Show detection boxes on tiles",
            "Draws what the last check saw on the camera's tile for ten seconds: solid \
             boxes for what counted, grey dashed ones for what didn't, with the reason.",
        );
    });

    group(ui, |ui| {
        ui.label(RichText::new("Privacy").size(14.0));
        help(
            ui,
            "The download is nvrlink's only internet request, and it is made only when you \
             click Download. It fetches one model file from github.com/mruiz42/nvrlink. Video \
             frames never leave this computer.",
        );
        ui.add_space(6.0);
        ui.label(RichText::new("Credits").size(14.0));
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            help(ui, "Detector:");
            ui.hyperlink_to(
                RichText::new("YOLOX").size(12.5),
                "https://github.com/Megvii-BaseDetection/YOLOX",
            );
            help(ui, "by Megvii (Apache-2.0), trained on");
            ui.hyperlink_to(
                RichText::new("COCO").size(12.5),
                "https://cocodataset.org/#termsofuse",
            );
            help(ui, "(");
            ui.hyperlink_to(
                RichText::new("CC BY 4.0").size(12.5),
                "https://creativecommons.org/licenses/by/4.0/",
            );
            help(ui, ").");
        });
    });
}

/// The state line and buttons under one model's radio row.
fn model_controls(ui: &mut egui::Ui, row: &ModelRow, m: &ModelsView, action: &mut Option<Action>) {
    let spec = row.spec;
    let download = |ui: &mut egui::Ui, label: String, action: &mut Option<Action>| {
        if ui
            .add_enabled(!m.busy, egui::Button::new(label))
            .on_hover_text("Connects to github.com once to fetch this file")
            .clicked()
        {
            *action = Some(Action::Model(ModelOp::Download(spec)));
        }
    };
    ui.horizontal_wrapped(|ui| match &row.state {
        ModelState::NotDownloaded => {
            ui.weak("Not downloaded");
            download(ui, format!("Download ({})", size_text(spec.bytes)), action);
        }
        ModelState::Checking => {
            ui.weak("Checking…");
        }
        ModelState::Downloading { received, total } => {
            let pct = percent(*received, *total);
            ui.weak(format!("Downloading {pct}%"));
            ui.add(egui::ProgressBar::new(pct as f32 / 100.0).desired_width(140.0));
            if ui.button("Cancel").clicked() {
                *action = Some(Action::Model(ModelOp::Cancel));
            }
        }
        ModelState::Ready => {
            match m.ms_per_frame {
                Some(ms) => ui.weak(format!("Ready · about {ms} ms per frame")),
                None => ui.weak("Ready"),
            };
            if ui
                .add_enabled(!m.busy, egui::Button::new("Remove"))
                .on_hover_text("Delete the file from this computer")
                .clicked()
            {
                *action = Some(Action::Model(ModelOp::Remove(spec)));
            }
        }
        ModelState::Failed(why) => {
            ui.colored_label(ERROR_TEXT, why);
            download(ui, "Download again".into(), action);
        }
    });
}

/// `NVRLINK_FAKE_MODEL=ready|downloading|failed`: model states for offline screenshots of
/// Settings → AI labels, so no download is needed. Honoured only when every camera is a
/// `--file` test clip, so nothing real can be faked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FakeModel {
    Ready,
    Downloading,
    Failed,
}

const FAKE_MODEL_ENV: &str = "NVRLINK_FAKE_MODEL";

/// The fake state asked for, if any.
pub fn fake_model(files_only: bool) -> Option<FakeModel> {
    decide_fake(std::env::var(FAKE_MODEL_ENV).ok().as_deref(), files_only)
}

fn decide_fake(v: Option<&str>, files_only: bool) -> Option<FakeModel> {
    let v = v?;
    let m = match v {
        "ready" => FakeModel::Ready,
        "downloading" => FakeModel::Downloading,
        "failed" => FakeModel::Failed,
        _ => {
            log::warn!("{FAKE_MODEL_ENV}={v} isn't ready, downloading or failed; ignored");
            return None;
        }
    };
    if !files_only {
        log::warn!("{FAKE_MODEL_ENV} works with --file test clips only; ignored");
        return None;
    }
    Some(m)
}

impl FakeModel {
    /// The model list to show: Standard in this state, Accurate not downloaded.
    pub fn view(self) -> ModelsView {
        let standard = match self {
            FakeModel::Ready => ModelState::Ready,
            FakeModel::Downloading => ModelState::Downloading {
                received: MODELS[0].bytes * 2 / 5,
                total: MODELS[0].bytes,
            },
            FakeModel::Failed => {
                ModelState::Failed("download failed: could not reach github.com".into())
            }
        };
        ModelsView {
            rows: vec![
                ModelRow {
                    spec: &MODELS[0],
                    state: standard,
                },
                ModelRow {
                    spec: &MODELS[1],
                    state: ModelState::NotDownloaded,
                },
            ],
            load: LoadStatus::Idle,
            load_progress: None,
            busy: self == FakeModel::Downloading,
            ms_per_frame: (self == FakeModel::Ready).then_some(115),
        }
    }

    /// Camera `i`'s fake built-in AI: the first has none, the second has it.
    pub fn caps(i: usize) -> AiCaps {
        match i {
            0 => AiCaps::NoAi,
            1 => AiCaps::HasAi,
            _ => AiCaps::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bc::bc_protocol::Encryption as E;

    #[test]
    fn auto_says_what_the_camera_last_reported() {
        let m = ControlMode::Auto;
        assert_eq!(control_mode_label(m, Some(false), "PTZ"), "Auto (no PTZ)");
        assert_eq!(control_mode_label(m, Some(true), "PTZ"), "Auto (PTZ)");
        assert_eq!(control_mode_label(m, None, "PTZ"), "Auto (not checked yet)");
        assert_eq!(control_mode_label(m, Some(false), ""), "Auto (no talk)");
        assert_eq!(
            control_mode_label(ControlMode::Hide, None, ""),
            "Never show"
        );
    }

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

    #[test]
    fn progress_percent_is_clamped() {
        assert_eq!(percent(0, 0), 0);
        assert_eq!(percent(40, 100), 40);
        assert_eq!(percent(150, 100), 100);
    }

    #[test]
    fn model_sizes_read_as_stated() {
        assert_eq!(size_text(MODELS[0].bytes), "36 MB");
        assert_eq!(size_text(MODELS[1].bytes), "~101 MB");
    }

    #[test]
    fn fake_model_needs_clips_and_a_known_value() {
        assert_eq!(decide_fake(Some("ready"), true), Some(FakeModel::Ready));
        assert_eq!(decide_fake(Some("ready"), false), None);
        assert_eq!(decide_fake(Some("bogus"), true), None);
        assert_eq!(decide_fake(None, true), None);
    }

    #[test]
    fn automatic_says_what_it_resolves_to() {
        assert_eq!(
            source_label(LabelSource::Automatic, AiCaps::NoAi),
            "Automatic (nvrlink, no built-in AI)"
        );
        assert!(
            source_label(LabelSource::Automatic, AiCaps::HasAi).starts_with("Automatic (camera")
        );
    }
}
