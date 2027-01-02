//! What a pan/tilt camera does by itself, in the Presets menu (see [`crate::guard`]).

use std::time::Duration;

use eframe::egui;

use crate::app::ERROR_TEXT;
use crate::guard::{Auto, Change, WAITS};
use crate::ptz::{Ptz, Question};

/// How long the toolbar says what was done.
const SAID_FOR: Duration = Duration::from_secs(6);

/// The lower part of the menu: what the camera reports, and nothing else. `may`: this login
/// may use it.
pub fn menu(ui: &mut egui::Ui, p: &mut Ptz, may: bool) {
    let seen = p.auto.seen();
    // One thing at a time: what is shown is what the camera has.
    let can = may && !p.auto.busy();
    if let Some(g) = seen.guard {
        ui.separator();
        ui.strong("Guard point");
        let saved = g.saved != Some(false);
        if !saved {
            ui.weak("None saved yet");
        }
        ui.horizontal(|ui| {
            let mut on = g.on;
            // (Off always works.)
            let switch = egui::Checkbox::new(&mut on, "Return to it after");
            if ui
                .add_enabled(can && (saved || g.on), switch)
                .on_hover_text("The camera turns back there when nobody moves it")
                .changed()
            {
                p.auto.change(Change::GuardOn(on));
            }
            let mut wait = p.wait.unwrap_or(g.wait);
            // What the camera has is never changed by showing it.
            let range = (*WAITS.start()).min(g.wait)..=(*WAITS.end()).max(g.wait);
            let drag = egui::DragValue::new(&mut wait)
                .range(range)
                .suffix(" s")
                .update_while_editing(false);
            let resp = ui.add_enabled(can, drag);
            if resp.dragged() {
                p.wait = Some(wait);
            } else {
                p.wait = None;
                if can && wait != g.wait {
                    p.auto.change(Change::GuardWait(wait));
                }
            }
        });
        ui.horizontal(|ui| {
            let go = ui.add_enabled(can && saved, egui::Button::new("Go there"));
            if go.clicked() {
                p.goto_guard();
                ui.close();
            }
            if ui
                .add_enabled(can, egui::Button::new("Save here…"))
                .on_hover_text("Make where the camera points now the guard point (asks first)")
                .clicked()
            {
                p.ask(Question::SaveGuard);
                ui.close();
            }
        });
    }
    if !seen.patrols.is_empty() {
        ui.separator();
        ui.strong("Patrols");
        for patrol in &seen.patrols {
            ui.horizontal(|ui| {
                let mut button = |label: &str, start: bool| {
                    if ui.add_enabled(can, egui::Button::new(label)).clicked() {
                        p.patrol(patrol.id, start);
                    }
                };
                // Where the camera doesn't tell, both are there.
                if patrol.running != Some(true) {
                    button("Start", true);
                }
                if patrol.running != Some(false) {
                    button("Stop", false);
                }
                ui.label(&patrol.name);
                if patrol.running == Some(true) {
                    ui.weak("running");
                }
            });
        }
    }
    if seen.tracking.is_some() || seen.calibrates {
        ui.separator();
    }
    if let Some(mut on) = seen.tracking
        && ui
            .add_enabled(can, egui::Checkbox::new(&mut on, "Auto-tracking"))
            .on_hover_text("The camera turns to follow what it detects")
            .changed()
    {
        p.auto.change(Change::Tracking(on));
    }
    if seen.calibrates
        && ui
            .add_enabled(can, egui::Button::new("Calibrate…"))
            .on_hover_text("For a camera that no longer finds its positions (asks first)")
            .clicked()
    {
        p.ask(Question::Calibrate);
        ui.close();
    }
    if p.auto.stale() {
        ui.weak("Not up to date: the camera didn't answer");
    }
    if let Some(e) = p.auto.error() {
        // (A menu stretches its lines to its width.)
        ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
            ui.colored_label(ERROR_TEXT, e);
        });
    }
}

/// In the toolbar: that something is under way, and what was done.
pub fn progress(ui: &mut egui::Ui, auto: &Auto) {
    if auto.busy() {
        ui.spinner();
    } else if let Some((what, at)) = auto.done()
        && at.elapsed() < SAID_FOR
    {
        ui.label(what);
        ui.ctx()
            .request_repaint_after(SAID_FOR.saturating_sub(at.elapsed()));
    }
}

/// The question, what it means, and the word on the button.
pub fn question(q: Question, camera: &str) -> (String, &'static str, &'static str) {
    match q {
        Question::SaveGuard => (
            format!("Save the guard point of {camera} here?"),
            "Where the camera points now replaces the guard point it has. The old one can't be \
             brought back.",
            "Save here",
        ),
        Question::Calibrate => (
            format!("Calibrate {camera}?"),
            "The camera turns all the way round, and doesn't watch its usual place meanwhile.",
            "Calibrate",
        ),
    }
}
