//! Settings → Devices → Users…: the list under a device, and the form to add a user or
//! change a password.

use bc::bc_protocol::Encryption;
use eframe::egui::{self, Color32, RichText};

use crate::app::ERROR_TEXT;
use crate::settings_ui::{Action, WARNING_TEXT, help};
use crate::users::{Form, Person, Task, Users, password_ids};

/// Draw the users of the device `prefix`, if they are open.
pub fn show(
    ui: &mut egui::Ui,
    users: &mut Users,
    prefix: &str,
    encryption: Option<Encryption>,
    action: &mut Option<Action>,
) {
    let Some(state) = users.get(prefix) else {
        return;
    };
    if !state.busy {
        users.seen(prefix);
    }
    ui.indent(("users", prefix), |ui| {
        let list = match &state.list {
            None => {
                ui.weak("Users: reading…");
                return;
            }
            Some(Err(why)) => {
                outcome(ui, state.outcome.as_ref());
                ui.horizontal(|ui| {
                    ui.colored_label(ERROR_TEXT, format!("Users not read: {why}"));
                    if ui.small_button("Try again").clicked() {
                        *action = Some(Action::ReadUsers(prefix.to_owned()));
                    }
                });
                return;
            }
            Some(Ok(list)) => list,
        };
        let may = list.may_change && !state.busy;
        egui::Grid::new(("users-list", prefix))
            .num_columns(3)
            .spacing([16.0, 4.0])
            .show(ui, |ui| {
                for p in &list.people {
                    ui.label(&p.name);
                    ui.weak(p.level_text());
                    row_buttons(ui, users, prefix, p, list.may_change, may, action);
                    ui.end_row();
                }
            });
        if !list.may_change {
            ui.weak(
                "Only an administrator can change these. You are signed in as a user who can't.",
            );
            return;
        }
        if state.busy {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.weak("Changing…");
            });
            return;
        }
        outcome(ui, state.outcome.as_ref());
        match &mut users.form {
            Some(f) if f.prefix == prefix => match form(ui, f, encryption) {
                Some(true) => *action = Some(Action::SendUserForm),
                Some(false) => {
                    users.close_form(ui.ctx());
                }
                None => {}
            },
            _ => {
                if ui.button("Add user…").clicked() {
                    users.open_form(ui.ctx(), prefix, Task::Add);
                }
            }
        }
    });
}

fn outcome(ui: &mut egui::Ui, outcome: Option<&Result<String, String>>) {
    match outcome {
        Some(Ok(done)) => ui.colored_label(Color32::from_rgb(120, 200, 130), done),
        Some(Err(why)) => ui.colored_label(ERROR_TEXT, format!("It went wrong: {why}")),
        None => return,
    };
}

fn row_buttons(
    ui: &mut egui::Ui,
    users: &mut Users,
    prefix: &str,
    p: &Person,
    shown: bool,
    enabled: bool,
    action: &mut Option<Action>,
) {
    if p.own {
        ui.weak("signed in here").on_hover_text(
            "Change this user in Reolink's own app: nvrlink's sign-in depends on it.",
        );
        return;
    }
    if !shown {
        ui.label("");
        return;
    }
    ui.add_enabled_ui(enabled, |ui| {
        ui.horizontal(|ui| {
            if ui.small_button("Change password…").clicked() {
                users.open_form(ui.ctx(), prefix, Task::Password(p.name.clone()));
            }
            if ui.small_button("Delete…").clicked() {
                *action = Some(Action::DeleteUser(prefix.to_owned(), p.name.clone()));
            }
        });
    });
}

/// Save (true) or Cancel (false), when one was clicked.
fn form(ui: &mut egui::Ui, f: &mut Form, encryption: Option<Encryption>) -> Option<bool> {
    const WIDTH: f32 = 220.0;
    let mut answer = None;
    ui.add_space(4.0);
    ui.label(match &f.task {
        Task::Add => RichText::new("New user").strong(),
        Task::Password(name) => RichText::new(format!("New password for {name}")).strong(),
    });
    egui::Grid::new("user-form")
        .num_columns(2)
        .spacing([12.0, 6.0])
        .show(ui, |ui| {
            if f.task == Task::Add {
                ui.label("Name");
                ui.add(egui::TextEdit::singleline(&mut f.name).desired_width(WIDTH));
                ui.end_row();
                ui.label("Level");
                ui.horizontal(|ui| {
                    ui.radio_value(&mut f.admin, false, "User")
                        .on_hover_text("Can watch, but not change the device's settings");
                    ui.radio_value(&mut f.admin, true, "Administrator")
                        .on_hover_text("Can change everything, other users too");
                });
                ui.end_row();
            }
            let [first, second] = password_ids();
            let show = f.show;
            let field = |text, id| {
                egui::TextEdit::singleline(text)
                    .id(id)
                    .password(!show)
                    .desired_width(WIDTH)
            };
            ui.label("Password");
            ui.horizontal(|ui| {
                ui.add(field(&mut f.password, first));
                let text = if show { "Hide" } else { "Show" };
                if ui.small_button(text).clicked() {
                    f.show = !show;
                }
            });
            ui.end_row();
            ui.label("Again");
            ui.add(field(&mut f.again, second));
            ui.end_row();
        });
    let problem = f.problem();
    if let Some(why) = problem.as_ref().filter(|p| !p.is_empty()) {
        ui.colored_label(ERROR_TEXT, why);
    }
    if !matches!(
        encryption,
        None | Some(Encryption::Aes | Encryption::FullAes)
    ) {
        ui.colored_label(
            WARNING_TEXT,
            "⚠ Not encrypted: anyone on your network can read this password as it is sent.",
        );
    }
    if f.task == Task::Add {
        help(
            ui,
            "The level can't be changed here later. To change it, delete the user and add them again.",
        );
    }
    ui.horizontal(|ui| {
        let verb = match f.task {
            Task::Add => "Add",
            Task::Password(_) => "Change password",
        };
        if ui
            .add_enabled(problem.is_none(), egui::Button::new(verb))
            .clicked()
        {
            answer = Some(true);
        }
        if ui.button("Cancel").clicked() {
            answer = Some(false);
        }
    });
    answer
}
