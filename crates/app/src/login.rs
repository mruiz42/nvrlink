//! Sign-in screen: asks for the NVR address, user and password inside the window.
//!
//! The password is moved out of the text field as soon as the user presses Connect and is
//! never logged. If "Remember password" is ticked it goes to the OS credential store (see
//! `creds`), and is deleted again after 14 days without a sign-in, on Sign out, or when
//! the device rejects it. The address, user and channel list are remembered in the app's
//! own settings.

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use bc::bc_protocol::StreamKind;
use eframe::egui::{self, Align, Color32, Layout, RichText, vec2};
use serde::{Deserialize, Serialize};

use crate::creds;
use crate::pipeline::{self, LiveOpts};

/// Storage key for the last connection details (never the password).
pub const STORAGE_KEY: &str = "last-connection";

/// What is remembered between launches.
#[derive(Clone, Serialize, Deserialize)]
pub struct Remembered {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub channels: String,
    /// A password for this host/user is in the OS credential store.
    #[serde(default)]
    pub saved_password: bool,
    /// Last successful sign-in (unix seconds), for the 14-day expiry.
    #[serde(default)]
    pub last_sign_in: u64,
}

impl Default for Remembered {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 9000,
            user: "admin".into(),
            channels: String::new(),
            saved_password: false,
            last_sign_in: 0,
        }
    }
}

impl Remembered {
    /// Delete the saved password (if any) from the credential store.
    pub fn forget_password(&mut self) {
        if self.saved_password {
            creds::forget(&self.user, &self.host, self.port);
            self.saved_password = false;
        }
    }
}

/// How to connect, from the command line: stream quality and whether to accept devices
/// that won't encrypt.
#[derive(Clone, Copy)]
pub struct ConnectOpts {
    pub stream: StreamKind,
    pub allow_weak: bool,
}

/// A signed-in NVR or camera.
#[derive(Clone)]
pub struct Session {
    pub host: IpAddr,
    pub port: u16,
    pub user: String,
    pub password: Arc<String>,
    pub channels: Vec<u8>,
    pub stream: StreamKind,
    /// Shared by all of this session's connections (see `LoginGuard`).
    pub guard: Arc<pipeline::LoginGuard>,
}

impl Session {
    pub fn live_opts(&self, channel: u8) -> LiveOpts {
        LiveOpts {
            host: self.host,
            port: self.port,
            user: self.user.clone(),
            password: self.password.clone(),
            channel,
            stream: self.stream,
            guard: self.guard.clone(),
        }
    }

    pub fn remembered(&self, channels: &str) -> Remembered {
        Remembered {
            host: self.host.to_string(),
            port: self.port,
            user: self.user.clone(),
            channels: channels.to_owned(),
            saved_password: false,
            last_sign_in: creds::now_secs(),
        }
    }
}

pub struct LoginForm {
    host: String,
    port: String,
    user: String,
    password: String,
    /// Empty = every channel the device reports.
    channels: String,
    opts: ConnectOpts,
    remember: bool,
    error: Option<String>,
    notice: Option<String>,
    pending: Option<Receiver<Result<Session, (String, bool)>>>,
    focus_password: bool,
    /// The saved connection this form was opened with.
    saved: Remembered,
    /// The current attempt uses the saved password.
    using_saved: bool,
    /// Sign in with the saved password on the first frame.
    auto: bool,
}

pub enum LoginEvent {
    /// Signed in. `remember`: store the password in the OS credential store.
    SignedIn {
        session: Session,
        remembered: Remembered,
        remember: bool,
    },
}

impl LoginForm {
    /// `r`: the last connection. If its saved password is still valid, the form signs in
    /// with it straight away; if it has expired, it is deleted.
    pub fn new(mut r: Remembered, opts: ConnectOpts) -> Self {
        let mut notice = None;
        if r.saved_password && creds::expired(r.last_sign_in, creds::now_secs()) {
            r.forget_password();
            notice =
                Some("Your saved password expired after 14 days. Please sign in again.".into());
        }
        let auto = r.saved_password;
        Self {
            host: r.host.clone(),
            port: r.port.to_string(),
            user: r.user.clone(),
            password: String::new(),
            channels: r.channels.clone(),
            opts,
            remember: r.saved_password || r.last_sign_in == 0,
            error: None,
            notice,
            pending: None,
            focus_password: !r.host.is_empty(),
            saved: r,
            using_saved: false,
            auto,
        }
    }

    /// Show an error above the form (e.g. why the previous session ended).
    pub fn with_error(mut self, e: impl Into<String>) -> Self {
        self.error = Some(e.into());
        self.auto = false;
        self
    }

    /// The saved connection, with any password-state changes made by this form.
    pub fn saved(&self) -> &Remembered {
        &self.saved
    }

    /// The form's fields still describe the saved connection.
    fn matches_saved(&self) -> bool {
        self.saved.saved_password
            && self.host.trim() == self.saved.host
            && self.user.trim() == self.saved.user
            && self.port.trim() == self.saved.port.to_string()
    }

    fn validate(&self) -> Result<(IpAddr, u16, Option<Vec<u8>>), String> {
        let host = self
            .host
            .trim()
            .parse::<IpAddr>()
            .map_err(|_| "Enter the NVR's IP address, e.g. 192.168.1.50".to_owned())?;
        let port = self
            .port
            .trim()
            .parse::<u16>()
            .map_err(|_| "The port must be a number (usually 9000)".to_owned())?;
        if self.user.trim().is_empty() {
            return Err("Enter a username".into());
        }
        if self.password.is_empty() && !self.matches_saved() {
            return Err("Enter the password".into());
        }
        let channels = if self.channels.trim().is_empty() {
            None
        } else {
            Some(
                crate::parse_channels(&self.channels)
                    .ok()
                    .filter(|c| !c.is_empty())
                    .ok_or("Channels: use a list like 0-6 or 0,2,5, or leave empty for all")?,
            )
        };
        Ok((host, port, channels))
    }

    fn submit(&mut self, rt: &tokio::runtime::Handle, repaint: pipeline::Repaint) {
        let (host, port, channels) = match self.validate() {
            Ok(v) => v,
            Err(e) => {
                self.error = Some(e);
                return;
            }
        };
        // Move the password out of the text field right away. An empty field means "use
        // the saved one" (validate() only allows that while the fields match it).
        self.using_saved = self.password.is_empty();
        let password = if self.using_saved {
            match creds::load(&self.saved.user, &self.saved.host, self.saved.port) {
                Some(p) => p,
                None => {
                    self.saved.saved_password = false;
                    self.error = Some("The saved password is gone; enter it again".into());
                    return;
                }
            }
        } else {
            std::mem::take(&mut self.password)
        };
        let password = Arc::new(password);
        let user = self.user.trim().to_owned();
        let opts = self.opts;
        let (tx, rx) = channel();
        self.pending = Some(rx);
        self.error = None;
        rt.spawn(async move {
            let mut session = Session {
                host,
                port,
                user,
                password,
                channels: channels.clone().unwrap_or_default(),
                stream: opts.stream,
                guard: pipeline::LoginGuard::new(opts.allow_weak),
            };
            let res = match pipeline::connect(&session.live_opts(0)).await {
                Ok(cam) => {
                    if channels.is_none() {
                        let n = cam
                            .get_support()
                            .await
                            .ok()
                            .and_then(|s| s.channel_num)
                            .unwrap_or(1)
                            .clamp(1, 64);
                        session.channels = (0..n as u8).collect();
                    }
                    let _ = cam.logout().await;
                    Ok(session)
                }
                Err(e) => Err(friendly_error(&e)),
            };
            let _ = tx.send(res);
            repaint();
        });
    }

    /// Draw the form. Returns an event once sign-in succeeded.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        rt: &tokio::runtime::Handle,
        repaint: &pipeline::Repaint,
    ) -> Option<LoginEvent> {
        let mut event = None;
        if self.auto {
            self.auto = false;
            self.submit(rt, repaint.clone());
        }
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(Ok(session)) => {
                    let remembered = session.remembered(self.channels.trim());
                    self.pending = None;
                    // Signing in as someone else (or elsewhere) drops the old saved password.
                    if !self.using_saved && self.saved.saved_password {
                        self.saved.forget_password();
                    }
                    event = Some(LoginEvent::SignedIn {
                        session,
                        remembered,
                        remember: self.remember,
                    });
                }
                Ok(Err((e, rejected))) => {
                    self.pending = None;
                    if rejected && self.using_saved {
                        // The saved password no longer works: delete it.
                        self.saved.forget_password();
                    }
                    self.error = Some(e);
                    self.focus_password = true;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.error = Some("Sign-in was interrupted; try again".into());
                }
            }
        }
        let busy = self.pending.is_some();
        let pw_hint = if self.matches_saved() { "saved" } else { "" };

        ui.with_layout(Layout::top_down(Align::Center), |ui| {
            ui.add_space((ui.available_height() * 0.18).max(16.0));
            ui.heading(RichText::new("nvrlink").size(28.0));
            ui.weak("Sign in to your NVR or camera");
            ui.add_space(16.0);
            let width = 300.0_f32.min(ui.available_width() - 32.0);
            let mut submit = false;
            ui.allocate_ui(vec2(width, 0.0), |ui| {
                ui.add_enabled_ui(!busy, |ui| {
                    egui::Grid::new("login-grid")
                        .num_columns(2)
                        .spacing([10.0, 8.0])
                        .show(ui, |ui| {
                            ui.label("Address");
                            let h = ui.add(
                                egui::TextEdit::singleline(&mut self.host)
                                    .hint_text("192.168.1.50")
                                    .desired_width(width - 90.0),
                            );
                            ui.end_row();
                            ui.label("Port");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.port)
                                    .desired_width(width - 90.0),
                            );
                            ui.end_row();
                            ui.label("User");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.user)
                                    .desired_width(width - 90.0),
                            );
                            ui.end_row();
                            ui.label("Password");
                            let p = ui.add(
                                egui::TextEdit::singleline(&mut self.password)
                                    .password(true)
                                    .hint_text(pw_hint)
                                    .desired_width(width - 90.0),
                            );
                            ui.end_row();
                            ui.label("Channels");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.channels)
                                    .hint_text("all (or e.g. 0-6)")
                                    .desired_width(width - 90.0),
                            );
                            ui.end_row();
                            ui.label("");
                            ui.checkbox(&mut self.remember, "Remember password")
                                .on_hover_text(
                                    "Stored in your system keychain. Forgotten after 14 days \
                                     without signing in, or when you sign out.",
                                );
                            ui.end_row();

                            if self.focus_password {
                                self.focus_password = false;
                                if self.host.is_empty() {
                                    h.request_focus();
                                } else {
                                    p.request_focus();
                                }
                            }
                            if p.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                submit = true;
                            }
                        });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        let btn = ui.add_sized(
                            [width, 30.0],
                            egui::Button::new(if busy { "Connecting…" } else { "Connect" }),
                        );
                        if btn.clicked() {
                            submit = true;
                        }
                    });
                });
                if busy {
                    ui.add_space(8.0);
                    ui.vertical_centered(|ui| ui.spinner());
                }
                if let Some(n) = &self.notice
                    && self.error.is_none()
                {
                    ui.add_space(8.0);
                    ui.label(n);
                }
                if let Some(e) = &self.error {
                    ui.add_space(8.0);
                    ui.colored_label(Color32::from_rgb(255, 140, 120), e);
                }
                ui.add_space(12.0);
                ui.weak(if self.remember {
                    "The password is stored only in your system keychain, and deleted on \
                     sign-out or after 14 days without a sign-in."
                } else {
                    "The password is kept in memory only and never saved."
                });
            });
            if submit && !busy {
                self.submit(rt, repaint.clone());
            }
        });
        event
    }
}

/// Turn a connection error into something a person can act on.
/// Returns the message, and whether the device rejected the credentials.
fn friendly_error(e: &anyhow::Error) -> (String, bool) {
    let msg = format!("{e:#}");
    let lower = msg.to_lowercase();
    if lower.contains("timed out connecting") || lower.contains("could not connect") {
        (
            "Can't reach the device. Check the address and port, and that this computer can \
             reach it."
                .into(),
            false,
        )
    } else if e.downcast_ref::<pipeline::Unencrypted>().is_some() {
        (
            "This device didn't agree to an encrypted connection, so nvrlink stopped before \
             sending your password. Old cameras on a trusted network can be allowed with \
             --allow-unencrypted."
                .into(),
            false,
        )
    } else if e.downcast_ref::<pipeline::Rejected>().is_some() {
        (
            "Sign-in failed: wrong user or password. (Reolink devices lock the account for a \
             while after several wrong attempts.)"
                .into(),
            true,
        )
    } else {
        (msg, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_real_rejection_forgets_the_password() {
        let rejected = anyhow::Error::new(bc::Error::CameraLoginFail).context(pipeline::Rejected);
        assert!(friendly_error(&rejected).1);
        let dropped =
            anyhow::Error::new(bc::Error::DroppedConnection).context("sign-in did not complete");
        assert!(!friendly_error(&dropped).1);
        let weak = anyhow::Error::new(bc::Error::WeakEncryption(bc::bc_protocol::Encryption::None))
            .context(pipeline::Unencrypted);
        let (msg, forget) = friendly_error(&weak);
        assert!(!forget);
        assert!(msg.contains("encrypted"));
    }
}
