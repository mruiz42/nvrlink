//! The "Tune AI" tab of the right panel: how strictly nvrlink's detector judges the selected
//! camera, a "Test now" button, and the picture and box list of its last check.
//!
//! Only drawing and edits of the settings happen here; running a test is the caller's job
//! (it gets a [`TuneAction`]).

use std::sync::Arc;
use std::time::Instant;

use eframe::egui::{self, RichText, TextureHandle, Ui};

use crate::evidence::Evidence;
use crate::evidence_ui::{box_list, picture_view, texture_of};
use crate::labeler::TestState;
use crate::playback::Kind;
use crate::settings::{
    self, CheckStream, Labels, MOVEMENT_RANGE, Mode, SCORE_RANGE, SIZE_RANGE, Sensitivity, Tuning,
};

/// What the tab asks the app to do.
pub enum TuneAction {
    /// Run one check of the camera now, with its settings as they are on screen.
    TestNow,
}

/// What the tab shows and edits for one camera.
pub struct TuneCtx<'a> {
    pub key: &'a str,
    pub name: &'a str,
    /// Where the camera's labels come from now.
    pub mode: Mode,
    pub labels: &'a mut Labels,
    pub alerts: &'a mut settings::Alerts,
    /// The camera's latest check, test or not.
    pub evidence: Option<&'a Arc<Evidence>>,
    pub test: Option<&'a TestState>,
    /// The detector is loaded and can judge.
    pub detector_ready: bool,
    /// The camera's device already has the most cameras watched.
    pub watch_full: bool,
    /// What watching the camera costs now, in cores, while it is watched.
    pub watch_cpu: Option<f32>,
}

/// What the tab keeps between frames: the texture of the picture it shows.
#[derive(Default)]
pub struct TuneUi {
    tex: Option<(Instant, TextureHandle)>,
}

const PRESETS: [(Sensitivity, &str); 3] = [
    (Sensitivity::Low, "Low"),
    (Sensitivity::Normal, "Normal"),
    (Sensitivity::High, "High"),
];

impl TuneUi {
    pub fn show(&mut self, ui: &mut Ui, c: TuneCtx) -> Option<TuneAction> {
        let TuneCtx {
            key,
            name,
            mode,
            labels,
            alerts,
            evidence,
            test,
            detector_ready,
            watch_full,
            watch_cpu,
        } = c;
        let mut action = None;
        ui.add_space(4.0);
        ui.strong(name);
        if mode == Mode::Camera {
            ui.weak(
                "This camera uses its own labels; choose nvrlink, Either or Both under Alerts \
                 to tune.",
            );
            return None;
        }
        ui.weak(match mode {
            Mode::Nvrlink => "Labels from nvrlink",
            Mode::Either => "Labels from the camera or nvrlink",
            _ => "Camera labels, checked by nvrlink",
        });
        ui.add_space(6.0);
        preset_row(ui, labels, key);
        if let Some(mut t) = labels.tuning_for(key)
            && custom_sliders(ui, &mut t)
        {
            labels.set_custom(key, Some(t));
        }
        ui.add_space(6.0);
        ui.label(RichText::new("Labels that count").size(13.0));
        ui.horizontal(|ui| {
            for kind in [Kind::Person, Kind::Vehicle, Kind::Animal] {
                let mut on = alerts.kinds_for(key)[kind.index()];
                if ui.checkbox(&mut on, kind.label()).changed() {
                    set_kind(alerts, key, kind, on);
                }
            }
        });
        ui.add_space(4.0);
        stream_row(ui, labels, key);
        if matches!(mode, Mode::Nvrlink | Mode::Either) {
            let mut on = labels.watching(key);
            // Turning it off is always possible; turning it on needs room on the device.
            let enabled = on || !watch_full;
            ui.add_enabled_ui(enabled, |ui| {
                if ui
                    .checkbox(&mut on, "Always watch")
                    .on_hover_text(
                        "nvrlink looks for movement itself, for a camera whose own motion \
                         detection misses things. It only starts checks; it never raises a \
                         plain motion alert.",
                    )
                    .on_disabled_hover_text(format!(
                        "At most {} cameras per device are watched",
                        crate::watch::MAX_WATCH_PER_DEVICE
                    ))
                    .changed()
                {
                    labels.set_watch(key, on);
                }
            });
            if let Some(cpu) = watch_cpu {
                ui.weak(format!(
                    "Watching costs {} of one core",
                    percent_of_core(cpu)
                ));
            }
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    detector_ready && test != Some(&TestState::Running),
                    egui::Button::new("Test now"),
                )
                .on_hover_text("Check this camera right now with the settings above")
                .clicked()
            {
                action = Some(TuneAction::TestNow);
            }
            match test {
                Some(TestState::Running) => {
                    ui.weak("Checking…");
                }
                Some(TestState::Failed(why)) => {
                    ui.colored_label(crate::app::ERROR_TEXT, sentence(why));
                }
                None => {}
            }
        });
        if !detector_ready {
            ui.weak("nvrlink's detector isn't running (Settings → AI labels).");
        }
        ui.add_space(6.0);
        self.last_check(ui, evidence);
        action
    }

    /// The picture, summary and box list of the camera's last check.
    fn last_check(&mut self, ui: &mut Ui, evidence: Option<&Arc<Evidence>>) {
        let Some(ev) = evidence else {
            ui.weak("No check yet. Press Test now.");
            return;
        };
        let what = if ev.test { "test" } else { "alert" };
        ui.label(
            RichText::new(format!(
                "Last check ({what}, {} s ago, {} ms)",
                ev.at.elapsed().as_secs(),
                ev.total_ms
            ))
            .size(13.0),
        );
        let found: Vec<String> = ev
            .report
            .found
            .iter()
            .map(|(l, s)| format!("{} {s:.2}", crate::evidence_ui::label_name(*l)))
            .collect();
        ui.weak(if found.is_empty() {
            "Found nothing".to_owned()
        } else {
            format!("Found {}", found.join(", "))
        });
        if let Some(pic) = &ev.picture {
            let stale = self.tex.as_ref().is_none_or(|(at, _)| *at != ev.at);
            if stale {
                self.tex = Some((ev.at, texture_of(ui.ctx(), "tune", pic)));
            }
            if let Some((_, tex)) = &self.tex {
                picture_view(ui, tex, ev, ui.available_width());
            }
        }
        ui.add_space(4.0);
        box_list(ui, ev);
    }
}

/// "about 7 %", or "less than 1 %" for next to nothing.
pub fn percent_of_core(cores: f32) -> String {
    if cores < 0.01 {
        "less than 1 %".to_owned()
    } else {
        format!("about {:.0} %", cores * 100.0)
    }
}

fn sentence(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or(String::new(), |f| {
        f.to_uppercase().collect::<String>() + c.as_str()
    })
}

/// Low / Normal / High / Custom for the camera.
fn preset_row(ui: &mut Ui, labels: &mut Labels, key: &str) {
    let custom = labels.custom.contains_key(key);
    let current = labels.sensitivity_for(key);
    ui.horizontal_wrapped(|ui| {
        ui.label("Sensitivity");
        for (s, text) in PRESETS {
            if ui.selectable_label(!custom && current == s, text).clicked() {
                labels.set_custom(key, None);
                labels.set_camera_sensitivity(key, Some(s));
            }
        }
        if ui.selectable_label(custom, "Custom").clicked() && !custom {
            // Starts from what the camera judges by now.
            labels.set_custom(key, Some(Tuning::from_preset(current)));
        }
    });
}

/// Sliders for a camera's own limits; whether anything changed.
fn custom_sliders(ui: &mut Ui, t: &mut Tuning) -> bool {
    let mut changed = false;
    for (label, c) in [
        ("Person", &mut t.person),
        ("Vehicle", &mut t.vehicle),
        ("Animal", &mut t.animal),
    ] {
        ui.label(RichText::new(label).size(12.5));
        changed |= ui
            .add(
                egui::Slider::new(&mut c.score, SCORE_RANGE)
                    .fixed_decimals(2)
                    .text("score"),
            )
            .on_hover_text("Least detection score: higher means fewer, surer finds")
            .changed();
        changed |= ui
            .add(
                egui::Slider::new(&mut c.min_size_pct, SIZE_RANGE)
                    .fixed_decimals(1)
                    .logarithmic(true)
                    .suffix(" %")
                    .text("size"),
            )
            .on_hover_text("Least height of the object, in percent of the picture height")
            .changed();
    }
    changed |= ui
        .add(
            egui::Slider::new(&mut t.movement, MOVEMENT_RANGE)
                .fixed_decimals(2)
                .text("movement"),
        )
        .on_hover_text("How far an object must move to count as moving, in box heights")
        .changed();
    changed
}

fn stream_row(ui: &mut Ui, labels: &mut Labels, key: &str) {
    let current = labels.check_stream_for(key);
    let text = |s: CheckStream| match s {
        CheckStream::Sub => "Sub stream (light)",
        CheckStream::Main => "Main stream (sharper, heavier)",
    };
    ui.horizontal_wrapped(|ui| {
        ui.label("Check with");
        egui::ComboBox::from_id_salt(("check-stream", key))
            .selected_text(text(current))
            .show_ui(ui, |ui| {
                for s in [CheckStream::Sub, CheckStream::Main] {
                    if ui.selectable_label(current == s, text(s)).clicked() {
                        labels.set_check_stream(key, s);
                    }
                }
            });
    })
    .response
    .on_hover_text(
        "The stream a check reads when the camera isn't on screen. With \"Always watch\" on, \
         checks read the sub stream that is already running.",
    );
}

/// Switch one kind of the camera's own alert kinds (it gets its own, starting from the
/// shared choice, the first time).
fn set_kind(alerts: &mut settings::Alerts, key: &str, kind: Kind, on: bool) {
    alerts.set_own_kinds(key, true);
    if let Some(kinds) = alerts.camera_kinds.get_mut(key) {
        kinds[kind.index()] = on;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_a_kind_gives_the_camera_its_own_kinds() {
        let mut a = settings::Alerts::default();
        let shared = a.kinds_for("a/ch0");
        set_kind(&mut a, "a/ch0", Kind::Animal, !shared[Kind::Animal.index()]);
        assert!(a.has_own_kinds("a/ch0"));
        assert_ne!(
            a.kinds_for("a/ch0")[Kind::Animal.index()],
            shared[Kind::Animal.index()]
        );
        assert_eq!(
            a.kinds_for("a/ch1"),
            shared,
            "others still follow the shared choice"
        );
    }

    #[test]
    fn small_costs_read_as_less_than_one_percent() {
        assert_eq!(percent_of_core(0.004), "less than 1 %");
        assert_eq!(percent_of_core(0.073), "about 7 %");
    }

    #[test]
    fn sentence_capitalises_the_first_letter() {
        assert_eq!(sentence("no video"), "No video");
        assert_eq!(sentence(""), "");
    }
}
