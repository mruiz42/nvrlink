//! Settings → Cameras: the settings kept in the cameras themselves.

use eframe::egui::{self, Color32, RichText};

use crate::app::ERROR_TEXT;
use crate::camera_settings::{CONTROLS, CameraSettings, Control, Kind, Outcome, Tab};
use crate::settings_ui::{Camera, group, help, title};
use crate::stream_settings;

/// What the section remembers while the window is open.
#[derive(Default)]
pub struct View {
    /// The camera picked (None: the first).
    pub camera: Option<String>,
    pub tab: Tab,
}

/// A control the camera has: its place in [`CONTROLS`], and its value.
type Shown<'a> = (usize, &'a Control, String);

/// How long "Saved" stays next to a control.
const SAVED_FOR: std::time::Duration = std::time::Duration::from_secs(4);

/// Draw the section. `open`: the settings of the camera picked, once the app has opened
/// them.
pub fn show(
    ui: &mut egui::Ui,
    view: &mut View,
    cameras: &[Camera],
    open: Option<&mut CameraSettings>,
) {
    title(ui, "Cameras");
    if cameras.is_empty() {
        ui.label("Sign in to a device to change its cameras' settings.");
        return;
    }
    let current = view
        .camera
        .clone()
        .unwrap_or_else(|| cameras[0].key.clone());
    let name = |k: &str| {
        let c = cameras.iter().find(|c| c.key == k);
        c.map_or("Pick a camera", |c| c.name.as_str()).to_owned()
    };
    let mut open = open;
    ui.horizontal(|ui| {
        egui::ComboBox::from_id_salt("settings-camera")
            .width(220.0)
            .selected_text(name(&current))
            .show_ui(ui, |ui| {
                for c in cameras {
                    if ui.selectable_label(c.key == current, &c.name).clicked() {
                        view.camera = Some(c.key.clone());
                    }
                }
            });
        if let Some(s) = open.as_deref_mut() {
            if s.reading() {
                ui.spinner();
            } else if ui
                .button("⟳")
                .on_hover_text("Read the settings from the camera again")
                .clicked()
            {
                s.reload();
            }
        }
    });
    help(
        ui,
        "These are kept in the camera, so they count for every app that uses it. Only what \
         this camera reports is shown.",
    );
    ui.add_space(8.0);
    let Some(s) = open else { return };
    if let Some(e) = s.error() {
        ui.colored_label(ERROR_TEXT, e);
        return;
    }
    ui.horizontal(|ui| {
        for t in Tab::ALL {
            let text = RichText::new(t.label()).size(14.0);
            if ui.selectable_label(view.tab == t, text).clicked() {
                view.tab = t;
            }
        }
    });
    s.show(view.tab);
    ui.add_space(6.0);

    // The controls this camera has, by heading.
    let mut groups: Vec<(&str, Vec<Shown>)> = Vec::new();
    for (n, c) in CONTROLS
        .iter()
        .enumerate()
        .filter(|(_, c)| c.tab == view.tab)
    {
        let Some(value) = s.value(n) else { continue };
        let heading = c.heading();
        match groups.last_mut() {
            Some((h, list)) if *h == heading => list.push((n, c, value)),
            _ => groups.push((heading, vec![(n, c, value)])),
        }
    }
    if groups.is_empty() {
        ui.weak(if s.reading() {
            "Reading…"
        } else {
            "This camera reports nothing for this page."
        });
    }
    if view.tab == Tab::Stream && !groups.is_empty() {
        help(
            ui,
            "Changes what is recorded too, from then on. The picture can stop for a moment \
             while the camera switches.",
        );
        ui.add_space(4.0);
    }
    if view.tab == Tab::Events && !groups.is_empty() {
        help(
            ui,
            "What the camera does by itself, also when nvrlink isn't running. Addresses, \
             servers and schedules are set up in Reolink's app.",
        );
        ui.add_space(4.0);
    }
    for (heading, controls) in groups {
        group(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(heading).size(14.0).strong());
                if controls.iter().all(|(n, ..)| s.read_only(*n)) {
                    ui.weak("View only").on_hover_text(
                        "The user you are signed in as may not change these on this camera.",
                    );
                }
            });
            ui.add_space(4.0);
            for (n, c, value) in controls {
                row(ui, s, n, c, &value);
            }
        });
    }
}

fn row(ui: &mut egui::Ui, s: &mut CameraSettings, n: usize, c: &Control, value: &str) {
    ui.horizontal(|ui| {
        let left = egui::Layout::left_to_right(egui::Align::Center);
        let label = ui
            .allocate_ui_with_layout(egui::vec2(150.0, 20.0), left, |ui| {
                ui.set_min_width(150.0);
                ui.label(c.label)
            })
            .inner;
        if !c.help.is_empty() {
            label.on_hover_text(c.help);
        }
        let may = !s.read_only(n);
        let picked = ui
            .add_enabled_ui(may, |ui| editor(ui, s, n, c, value))
            .inner;
        if let Some(new) = picked {
            s.set(n, new);
        }
        match s.outcome(n) {
            Some(Outcome::Saving(_)) => {
                ui.spinner();
            }
            Some(Outcome::Saved(at)) if at.elapsed() < SAVED_FOR => {
                ui.colored_label(Color32::from_rgb(120, 200, 130), "Saved");
                ui.ctx()
                    .request_repaint_after(SAVED_FOR.saturating_sub(at.elapsed()));
            }
            _ => {}
        }
    });
    if let Some(Outcome::Failed(why)) = s.outcome(n) {
        ui.colored_label(ERROR_TEXT, format!("Not changed: {why}"));
    }
    if let Some((asked, question)) = c.confirm
        && s.asking.as_ref().is_some_and(|(a, _)| *a == n)
    {
        ui.horizontal(|ui| {
            ui.label(question);
            let off = matches!(c.kind, Kind::Switch { off, .. } if off == asked);
            let yes = if off { "Switch off" } else { "Switch on" };
            if ui.button(yes).clicked() {
                s.answer(true);
            }
            if ui.button("Cancel").clicked() {
                s.answer(false);
            }
        });
    }
}

/// The control itself; returns the camera's word for a value picked.
fn editor(
    ui: &mut egui::Ui,
    s: &mut CameraSettings,
    n: usize,
    c: &Control,
    value: &str,
) -> Option<String> {
    match c.kind {
        Kind::Switch { on, off } => {
            let mut checked = value == on;
            ui.checkbox(&mut checked, "")
                .changed()
                .then(|| if checked { on } else { off }.to_owned())
        }
        Kind::Choice(_) | Kind::Stream(_) => {
            let all = s.choices(n);
            let mut picked = None;
            let named = match c.kind {
                Kind::Stream(v) => Some(stream_settings::label(v, value)),
                _ => all.iter().find(|(v, _)| v == value).map(|(_, l)| l.clone()),
            };
            let named = named.unwrap_or_else(|| value.to_owned());
            if all.iter().all(|(v, _)| v == value) {
                // Nothing else to pick.
                ui.label(named);
                return None;
            }
            egui::ComboBox::from_id_salt(("camera-setting", n))
                .width(180.0)
                // One this list doesn't know stays as it is until another is picked.
                .selected_text(named)
                .show_ui(ui, |ui| {
                    for (v, l) in all {
                        if ui.selectable_label(v == value, l).clicked() && v != value {
                            picked = Some(v);
                        }
                    }
                });
            picked
        }
        Kind::Info(words, after) => {
            let word = words.iter().find(|(w, _)| *w == value);
            ui.label(word.map_or_else(|| format!("{value}{after}"), |(_, l)| (*l).to_owned()));
            None
        }
        Kind::Slider { lo, hi, flip } => {
            let turn = |v: i64| if flip { lo + hi - v } else { v };
            let Ok(now) = value.parse::<i64>() else {
                ui.weak(value);
                return None;
            };
            let moving = s.moving.filter(|(m, _)| *m == n).map(|(_, v)| v);
            let mut shown = moving.unwrap_or(turn(now));
            let resp = ui.add(egui::Slider::new(&mut shown, lo..=hi));
            if resp.changed() {
                s.moving = Some((n, shown));
            }
            // Let go, or typed and left: one change, not one for every step on the way.
            let held = resp.dragged() || resp.has_focus();
            match s.moving {
                Some((m, v)) if m == n && !held => {
                    s.moving = None;
                    Some(turn(v).to_string())
                }
                _ => None,
            }
        }
    }
}
