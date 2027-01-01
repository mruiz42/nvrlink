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
use crate::discover::{self, Finder};
use crate::pipeline::{self, LiveOpts};

/// Storage key for the last connection details (never the password).
pub const STORAGE_KEY: &str = "last-connection";
/// Storage key for every device signed in to (never passwords), most recent first.
pub const DEVICES_KEY: &str = "devices";
/// Why a saved device is offline when it refused encryption (sidebar, Settings).
pub const WONT_ENCRYPT: &str = "Won't encrypt the connection";
/// What connecting without encryption exposes, said before the user chooses it.
const UNENCRYPTED_RISK: &str = "Anyone on your network can watch this device's video and \
     read the commands nvrlink sends. The password goes as a hash that can be guessed if \
     it's weak.";

/// Most devices remembered.
const MAX_DEVICES: usize = 12;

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
    /// The device's name, once known (shown in the device list).
    #[serde(default)]
    pub label: String,
    /// Channels it had when last signed in (0: not known yet). One means a single
    /// camera, listed under Devices in the sidebar; more, an NVR with a group of its own.
    #[serde(default)]
    pub channel_count: usize,
    /// The user allowed this device (this address and port only) to connect without
    /// encryption, and asked to remember that. Read from the device list only, never from
    /// the last-connection copy (see `allows_unencrypted`).
    #[serde(default)]
    pub allow_unencrypted: bool,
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
            label: String::new(),
            channel_count: 0,
            allow_unencrypted: false,
        }
    }
}

impl Remembered {
    /// The same device (address and port).
    pub fn same_device(&self, other: &Remembered) -> bool {
        self.host == other.host && self.port == other.port
    }

    /// "Living room camera (192.0.2.25)", or just the address.
    pub fn title(&self) -> String {
        let addr = if self.port == 9000 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        };
        if self.label.is_empty() {
            addr
        } else {
            format!("{} ({addr})", self.label)
        }
    }

    /// Delete the saved password (if any) from the credential store.
    pub fn forget_password(&mut self) {
        self.forget_password_with(&mut keychain_forget);
    }

    /// `forget_password` with the delete passed in (tests use a fake keychain).
    fn forget_password_with(&mut self, forget: &mut Forget) {
        if self.saved_password {
            forget(self);
            self.saved_password = false;
        }
    }
}

/// Deletes one device's saved password; the real one is `keychain_forget`.
pub type Forget<'a> = dyn FnMut(&Remembered) + 'a;

/// Delete `r`'s entry from the OS credential store.
pub fn keychain_forget(r: &Remembered) {
    creds::forget(&r.user, &r.host, r.port);
}

/// At start: delete every remembered device's saved password that went 14 days without
/// a sign-in (not just the last connection's, which `LoginForm::new` also covers).
pub fn expire_saved(devices: &mut [Remembered], now: u64, forget: &mut Forget) {
    for d in devices
        .iter_mut()
        .filter(|d| creds::expired(d.last_sign_in, now))
    {
        d.forget_password_with(forget);
    }
}

/// Sign out, or a rejected password: delete the saved password of the device `is`
/// picks, in the device list and in the last connection. Other devices keep theirs.
pub fn forget_saved_password(
    devices: &mut [Remembered],
    last: &mut Option<Remembered>,
    is: impl Fn(&Remembered) -> bool,
    forget: &mut Forget,
) {
    for d in devices.iter_mut().filter(|d| is(d)) {
        d.forget_password_with(forget);
    }
    if let Some(r) = last.as_mut().filter(|r| is(r)) {
        // Same keychain entry as the listed device's (if it's listed): delete it once more
        // in case it isn't; a missing entry is not an error.
        r.forget_password_with(forget);
    }
}

/// Remove device: drop it from the device list, and from the last connection (which the
/// sign-in form would otherwise open on), falling back to the next device. Its keychain
/// entry goes too.
///
/// The entry is deleted whatever `saved_password` says: nothing will point at it again,
/// and the flag can be stale (a copy in the sign-in form, a failed earlier delete).
/// Deleting a missing entry is harmless.
pub fn forget_device(
    devices: &mut Vec<Remembered>,
    last: &mut Option<Remembered>,
    is: impl Fn(&Remembered) -> bool,
    forget: &mut Forget,
) {
    let mut gone: Vec<Remembered> = Vec::new();
    devices.retain(|d| {
        let keep = !is(d);
        if !keep {
            gone.push(d.clone());
        }
        keep
    });
    if let Some(r) = last.as_ref().filter(|r| is(r)) {
        gone.push(r.clone());
        *last = devices.first().cloned();
    }
    gone.dedup_by(|a, b| same_entry(a, b));
    for r in &gone {
        forget(r);
    }
}

/// Remove exception: the device `is` picks must encrypt again, in the device list and in
/// the last connection. Other devices keep theirs.
pub fn forget_unencrypted(
    devices: &mut [Remembered],
    last: &mut Option<Remembered>,
    is: impl Fn(&Remembered) -> bool,
) {
    for d in devices.iter_mut().filter(|d| is(d)) {
        d.allow_unencrypted = false;
    }
    if let Some(r) = last.as_mut().filter(|r| is(r)) {
        r.allow_unencrypted = false;
    }
}

/// Remember for this device (the form's offer): `host`:`port` in `devices` may connect
/// without encryption from now on.
pub fn remember_unencrypted(devices: &mut [Remembered], host: &str, port: u16) {
    for d in devices
        .iter_mut()
        .filter(|d| d.host == host && d.port == port)
    {
        d.allow_unencrypted = true;
    }
}

/// What to do with a session (or a finished sign-in) whose permission to skip encryption
/// may have been withdrawn since it started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recheck {
    /// Still allowed (or it encrypts anyway and was never allowed otherwise): nothing.
    Keep,
    /// No longer allowed, but it is encrypted: keep it, requiring AES from now on.
    RequireAes,
    /// No longer allowed and not encrypted: end it.
    Refuse,
}

/// `allowed`: whether the device may still connect without encryption (see
/// `allows_unencrypted`); `encryption`: what the session agreed to, if it signed in.
pub fn recheck(allowed: bool, encryption: Option<bc::bc_protocol::Encryption>) -> Recheck {
    if allowed {
        Recheck::Keep
    } else if encryption.is_some_and(|e| e.is_strong()) {
        Recheck::RequireAes
    } else {
        Recheck::Refuse
    }
}

/// Whether a sign-in to `host`:`port` may accept a device that won't encrypt: with
/// `--allow-unencrypted` (`cli`, every device, this run), or when that exact device in
/// `known` (the device list) has a remembered exception. Never any other address or port.
pub fn allows_unencrypted(cli: bool, known: &[Remembered], host: &str, port: u16) -> bool {
    cli || known
        .iter()
        .any(|k| k.allow_unencrypted && k.host == host && k.port == port)
}

/// The same keychain entry (user, address and port).
fn same_entry(a: &Remembered, b: &Remembered) -> bool {
    a.same_device(b) && a.user == b.user
}

/// Put `r` first in the device list, replacing the same device (keeping its name if `r`
/// has none). Keychain entries nothing points at any more are deleted through `forget`:
/// the replaced device's when `r` signs in as another user, and those of devices pushed
/// off the end of the list. A device still signed in (`in_use`) is never pushed off: the
/// oldest one that isn't goes instead, and with all of them signed in the list grows past
/// [`MAX_DEVICES`] until one signs out. (Pushed off while signed in, its saved password
/// would have nothing left to delete it on sign-out or expiry.)
pub fn upsert(
    devices: &mut Vec<Remembered>,
    mut r: Remembered,
    in_use: impl Fn(&Remembered) -> bool,
    forget: &mut Forget,
) {
    if let Some(i) = devices.iter().position(|d| d.same_device(&r)) {
        let old = devices.remove(i);
        if old.user != r.user {
            forget(&old);
        }
        if r.label.is_empty() {
            r.label = old.label;
        }
        if r.channel_count == 0 {
            r.channel_count = old.channel_count;
        }
        // The exception comes from the list only: `r` may be a stale copy (a sign-in started
        // before Remove exception) and must not bring it back. A new one is added with
        // `remember_unencrypted`.
        r.allow_unencrypted = old.allow_unencrypted;
    } else {
        r.allow_unencrypted = false;
    }
    devices.insert(0, r);
    while devices.len() > MAX_DEVICES {
        // The oldest device not signed in; never the one just added (index 0).
        let Some(i) = (1..devices.len()).rev().find(|&i| !in_use(&devices[i])) else {
            log::info!(
                "{} devices remembered, all signed in: the list stays over {MAX_DEVICES}",
                devices.len()
            );
            break;
        };
        forget(&devices.remove(i));
    }
}

/// What a background sign-in ends with.
pub type SignInResult = Result<Session, SignInError>;

/// Why a sign-in failed: a message a person can act on, and what kind of failure it was.
#[derive(Clone, Debug)]
pub struct SignInError {
    pub msg: String,
    pub kind: ErrorKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The device rejected the user name or password.
    Rejected,
    /// The device wouldn't agree to encryption; nvrlink stopped before sending the
    /// password. Connecting without encryption is the user's call.
    Unencrypted,
    Other,
}

impl SignInError {
    fn other(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            kind: ErrorKind::Other,
        }
    }

    /// The password is wrong (and a saved one must be deleted).
    pub fn rejected(&self) -> bool {
        self.kind == ErrorKind::Rejected
    }
}

/// Sign in to a device in the background (the form, or a saved device at start). `channels`
/// None: every channel the device reports.
#[allow(clippy::too_many_arguments)]
pub fn sign_in(
    rt: &tokio::runtime::Handle,
    repaint: pipeline::Repaint,
    host: IpAddr,
    port: u16,
    user: String,
    password: Arc<String>,
    channels: Option<Vec<u8>>,
    opts: ConnectOpts,
) -> Receiver<SignInResult> {
    let (tx, rx) = channel();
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
                Ok(session)
            }
            Err(e) => Err(friendly_error(&e)),
        };
        let _ = tx.send(res);
        repaint();
    });
    rx
}

/// Sign in to a remembered device with its saved password, if it has one that hasn't
/// expired. `known`: the device list, which says whether `r` may connect unencrypted.
pub fn sign_in_saved(
    rt: &tokio::runtime::Handle,
    repaint: pipeline::Repaint,
    r: &Remembered,
    known: &[Remembered],
    opts: ConnectOpts,
) -> Option<Receiver<SignInResult>> {
    if !r.saved_password || creds::expired(r.last_sign_in, creds::now_secs()) {
        return None;
    }
    let host = r.host.parse().ok()?;
    let password = creds::load(&r.user, &r.host, r.port)?;
    let channels = crate::parse_channels(&r.channels)
        .ok()
        .filter(|c| !c.is_empty());
    Some(sign_in(
        rt,
        repaint,
        host,
        r.port,
        r.user.clone(),
        Arc::new(password),
        channels,
        ConnectOpts {
            allow_weak: allows_unencrypted(opts.allow_weak, known, &r.host, r.port),
            ..opts
        },
    ))
}

/// How to connect: stream quality and whether to accept a device that won't encrypt (from
/// the command line for every device; per device for one sign-in, see
/// `allows_unencrypted`).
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
            handle: None,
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
            label: String::new(),
            channel_count: self.channels.len(),
            allow_unencrypted: false,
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
    pending: Option<Receiver<SignInResult>>,
    focus_password: bool,
    /// The saved connection this form was opened with.
    saved: Remembered,
    /// The current attempt uses the saved password.
    using_saved: bool,
    /// Sign in with the saved password on the first frame.
    auto: bool,
    /// Devices signed in to before, to pick from.
    devices: Vec<Remembered>,
    /// Shown in a window over the app (adding a device), not as the whole screen.
    compact: bool,
    /// Devices found on the network (the Add device window, or the first-run screen;
    /// started on first draw).
    finder: Option<Finder>,
    /// Address and port of each device already added, marked in the found list.
    added: Vec<(String, u16)>,
    /// Another network to scan (empty: this computer's own), and why it was refused.
    scan_range: String,
    range_error: Option<String>,
    /// Address and port of each device with a remembered encryption exception.
    exceptions: Vec<(String, u16)>,
    /// The sign-in under way (`pending`), kept to offer connecting without encryption if
    /// the device refuses it.
    attempt: Option<Attempt>,
    /// The device refused encryption: Connect without encryption is offered.
    offer: Option<UnencryptedOffer>,
    /// The sign-in under way connects without encryption, and the user asked to remember
    /// that for the device.
    remember_unencrypted: bool,
    /// `NVRLINK_FAKE_DEVICES`: no network at all (fake found devices, Connect does
    /// nothing).
    offline: bool,
}

/// A sign-in from the form: which device, and the password it used.
struct Attempt {
    host: String,
    port: u16,
    user: String,
    password: Arc<String>,
    using_saved: bool,
    /// Encryption may be skipped only because of the device's exception (not the offer or
    /// `--allow-unencrypted`): checked again when the sign-in ends.
    via_exception: bool,
}

/// Connect without encryption, offered after `host`:`port` refused encryption. Kept only
/// while the form still names that device as that user (see `applies`).
struct UnencryptedOffer {
    host: String,
    port: u16,
    user: String,
    /// The password of the refused attempt (it was never sent: nvrlink stops before), so
    /// one click connects. `None` when the refusal came from a background sign-in: the
    /// form's field or the saved password is used then.
    password: Option<Arc<String>>,
    using_saved: bool,
    /// "Remember for this device" is ticked.
    remember: bool,
}

impl UnencryptedOffer {
    fn from_attempt(a: Attempt) -> Self {
        Self {
            host: a.host,
            port: a.port,
            user: a.user,
            password: Some(a.password),
            using_saved: a.using_saved,
            remember: false,
        }
    }

    /// The offer still applies to a form showing these fields: same address, port and user.
    fn applies(&self, host: &str, port: &str, user: &str) -> bool {
        host.trim() == self.host
            && port.trim().parse::<u16>().ok() == Some(self.port)
            && user.trim() == self.user
    }
}

pub enum LoginEvent {
    /// Signed in. `remember`: store the password in the OS credential store.
    SignedIn {
        session: Session,
        remembered: Remembered,
        remember: bool,
        /// Connected without encryption, and the user asked to remember that for this
        /// device.
        remember_unencrypted: bool,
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
            devices: Vec::new(),
            compact: false,
            finder: None,
            added: Vec::new(),
            scan_range: String::new(),
            range_error: None,
            exceptions: Vec::new(),
            attempt: None,
            offer: None,
            remember_unencrypted: false,
            offline: false,
        }
    }

    /// `NVRLINK_FAKE_DEVICES`: no network (fake found devices; Connect does nothing).
    pub fn offline(mut self) -> Self {
        self.offline = true;
        self
    }

    /// The form opened for a saved device that refused encryption in a background sign-in:
    /// offer to connect it without encryption (with the typed or the saved password).
    pub fn with_unencrypted_offer(mut self) -> Self {
        if let Ok(port) = self.port.trim().parse() {
            self.offer = Some(UnencryptedOffer {
                host: self.host.trim().to_owned(),
                port,
                user: self.user.trim().to_owned(),
                password: None,
                using_saved: false,
                remember: false,
            });
        }
        self
    }

    /// For the Add device window: no big heading, and an empty form unless `r` is given.
    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    /// Offer these devices to pick from.
    pub fn with_devices(mut self, devices: Vec<Remembered>) -> Self {
        self.devices = devices;
        self
    }

    /// Devices already added (any of `known`), marked in the "On this network" list.
    pub fn with_added(mut self, known: &[Remembered]) -> Self {
        self.added = known.iter().map(|k| (k.host.clone(), k.port)).collect();
        self
    }

    /// The devices of `known` (the device list) allowed to connect without encryption.
    /// Set before every frame from the live list, so Remove exception applies to a form
    /// already open.
    pub fn set_exceptions(&mut self, known: &[Remembered]) {
        self.exceptions.clear();
        self.exceptions.extend(
            known
                .iter()
                .filter(|k| k.allow_unencrypted)
                .map(|k| (k.host.clone(), k.port)),
        );
    }

    /// The finished sign-in skipped encryption only on the device's exception, and the
    /// exception has been removed since. Encrypted after all: it stays, requiring AES from
    /// now on.
    fn exception_withdrawn(&self, session: &Session) -> bool {
        let Some(a) = self.attempt.as_ref().filter(|a| a.via_exception) else {
            return false;
        };
        let allowed = self.allow_weak_for(&a.host, a.port);
        match recheck(allowed, session.guard.encryption()) {
            Recheck::Keep => false,
            Recheck::RequireAes => {
                session.guard.require_aes();
                false
            }
            Recheck::Refuse => true,
        }
    }

    /// Whether a sign-in to `host`:`port` from this form may accept no encryption.
    fn allow_weak_for(&self, host: &str, port: u16) -> bool {
        self.opts.allow_weak || self.exceptions.iter().any(|(h, p)| h == host && *p == port)
    }

    /// The device list, as changed here (a device forgotten, a password expired).
    pub fn devices(&self) -> &[Remembered] {
        &self.devices
    }

    /// Fill the form from a remembered device; sign in at once if its password is saved.
    fn pick(&mut self, mut r: Remembered) {
        self.error = None;
        self.notice = None;
        self.offer = None;
        if r.saved_password && creds::expired(r.last_sign_in, creds::now_secs()) {
            r.forget_password();
            self.notice =
                Some("Your saved password expired after 14 days. Please sign in again.".into());
        }
        self.host = r.host.clone();
        self.port = r.port.to_string();
        self.user = r.user.clone();
        self.channels = r.channels.clone();
        self.password.clear();
        self.remember = r.saved_password || r.last_sign_in == 0;
        self.auto = r.saved_password;
        self.focus_password = true;
        if let Some(d) = self.devices.iter_mut().find(|d| d.same_device(&r)) {
            d.saved_password = r.saved_password;
        }
        self.saved = r;
    }

    /// Show an error above the form (e.g. why the previous session ended).
    pub fn with_error(mut self, e: impl Into<String>) -> Self {
        self.error = Some(e.into());
        self.auto = false;
        self
    }

    /// The saved connection's password is no longer in the credential store: the form's
    /// list must not say it is.
    fn saved_password_gone(&mut self) {
        self.saved.saved_password = false;
        let saved = &self.saved;
        for d in &mut self.devices {
            if d.same_device(saved) && d.user == saved.user {
                d.saved_password = false;
            }
        }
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

    /// The form's address, port and channels. `need_password`: the password must be typed
    /// or saved (not when an offer brings the one already used).
    fn validate(&self, need_password: bool) -> Result<(IpAddr, u16, Option<Vec<u8>>), String> {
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
        if need_password && self.password.is_empty() && !self.matches_saved() {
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
        self.start(rt, repaint, None);
    }

    /// Sign in with the form's details. `unencrypted`: the user chose Connect without
    /// encryption on this offer; otherwise encryption is required unless the device has an
    /// exception (or `--allow-unencrypted`).
    fn start(
        &mut self,
        rt: &tokio::runtime::Handle,
        repaint: pipeline::Repaint,
        unencrypted: Option<UnencryptedOffer>,
    ) {
        if self.offline {
            self.error = Some("Fake devices (NVRLINK_FAKE_DEVICES): nothing connects.".into());
            return;
        }
        let kept = self.kept_password(unencrypted.as_ref());
        let (host, port, channels) = match self.validate(kept.is_none()) {
            Ok(v) => v,
            Err(e) => {
                self.error = Some(e);
                // Keep offering: the user may only have to type the password.
                self.offer = unencrypted;
                return;
            }
        };
        let password = match kept {
            Some(p) => {
                self.using_saved = unencrypted.as_ref().is_some_and(|o| o.using_saved);
                p
            }
            None => {
                // Move the password out of the text field right away. An empty field means
                // "use the saved one" (validate() only allows that while the fields match
                // it).
                self.using_saved = self.password.is_empty();
                let p = if self.using_saved {
                    match creds::load(&self.saved.user, &self.saved.host, self.saved.port) {
                        Some(p) => p,
                        None => {
                            self.saved_password_gone();
                            self.error = Some("The saved password is gone; enter it again".into());
                            self.offer = unencrypted;
                            return;
                        }
                    }
                } else {
                    std::mem::take(&mut self.password)
                };
                Arc::new(p)
            }
        };
        let user = self.user.trim().to_owned();
        let via_exception = unencrypted.is_none()
            && !self.opts.allow_weak
            && self.allow_weak_for(&host.to_string(), port);
        let opts = ConnectOpts {
            allow_weak: unencrypted.is_some() || self.allow_weak_for(&host.to_string(), port),
            ..self.opts
        };
        self.remember_unencrypted = unencrypted.is_some_and(|o| o.remember);
        self.attempt = Some(Attempt {
            host: host.to_string(),
            port,
            user: user.clone(),
            password: password.clone(),
            using_saved: self.using_saved,
            via_exception,
        });
        self.pending = Some(sign_in(
            rt, repaint, host, port, user, password, channels, opts,
        ));
        self.error = None;
    }

    /// The password Connect without encryption reuses from the refused attempt: none when
    /// one has been typed since (it wins: resending the old one could count toward the
    /// device's lockout), or when the offer kept none.
    fn kept_password(&self, offer: Option<&UnencryptedOffer>) -> Option<Arc<String>> {
        offer
            .and_then(|o| o.password.clone())
            .filter(|_| self.password.is_empty())
    }

    /// The offer to connect without encryption, under the form while it applies.
    fn offer_box(&mut self, ui: &mut egui::Ui) -> OfferChoice {
        let Some(offer) = &mut self.offer else {
            return OfferChoice::None;
        };
        let mut choice = OfferChoice::None;
        ui.add_space(8.0);
        egui::Frame::group(ui.style())
            .stroke(egui::Stroke::new(1.0, WARNING))
            .show(ui, |ui| {
                ui.colored_label(
                    WARNING,
                    RichText::new("Connect without encryption?").strong(),
                );
                ui.label(UNENCRYPTED_RISK);
                ui.add_space(4.0);
                ui.checkbox(&mut offer.remember, "Remember for this device")
                    .on_hover_text(
                        "Don't ask again for this address and port. Listed in Settings → \
                         Devices, where you can remove it.",
                    );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui.button("Connect without encryption").clicked() {
                        choice = OfferChoice::Connect;
                    }
                    if ui.button("Cancel").clicked() {
                        choice = OfferChoice::Cancel;
                    }
                });
            });
        choice
    }

    /// The "On this network" list with its Refresh and Scan buttons. Returns the device
    /// clicked, if any.
    fn network_list(&mut self, ui: &mut egui::Ui, width: f32) -> Option<discover::Found> {
        let f = self.finder.as_mut()?;
        let busy = f.searching() || f.scanning();
        let mut clicked = None;
        ui.horizontal(|ui| {
            ui.label(RichText::new("On this network").strong());
            if busy {
                ui.spinner();
            }
        });
        if f.found().is_empty() {
            ui.weak(if busy {
                "Searching…"
            } else {
                "Nothing answered. Try Scan this network, or enter the address below."
            });
        }
        egui::ScrollArea::vertical()
            .id_salt("found-devices")
            .max_height(150.0)
            .show(ui, |ui| {
                // Left-aligned like the heading (the screen's layout centers).
                ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                    for d in f.found() {
                        let host = d.host.to_string();
                        let text = if self.added.contains(&(host.clone(), d.port)) {
                            format!("{} · added", d.label())
                        } else {
                            d.label()
                        };
                        let current = self.host.trim() == host
                            && self.port.trim().parse::<u16>().ok() == Some(d.port);
                        if ui
                            .add(
                                egui::Button::selectable(current, text)
                                    .min_size(egui::vec2(width, 22.0)),
                            )
                            .on_hover_text("Fill in this address; you still enter the password")
                            .clicked()
                        {
                            clicked = Some(d.clone());
                        }
                    }
                });
            });
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!f.searching(), egui::Button::new("Refresh"))
                .on_hover_text("Search the network again")
                .clicked()
            {
                f.search();
            }
            if ui
                .add_enabled(!f.scanning(), egui::Button::new("Scan this network"))
                .on_hover_text(
                    "Try port 9000 on every address of this computer's networks, for devices \
                     that don't answer the search. Shows addresses only; nothing signs in.",
                )
                .clicked()
            {
                f.scan(None);
            }
        });
        // Devices on another network (a camera VLAN, say): the search's broadcast doesn't
        // get there, but a scan of the typed range does.
        let mut range_error = None;
        ui.horizontal(|ui| {
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.scan_range)
                    .hint_text("Other network, e.g. 192.0.2.0/24")
                    .desired_width(width - 70.0),
            );
            let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let go = ui
                .add_enabled(
                    !f.scanning() && !self.scan_range.trim().is_empty(),
                    egui::Button::new("Scan"),
                )
                .on_hover_text(
                    "Try port 9000 on every address of this network (up to a /22). \
                     Shows addresses only; nothing signs in.",
                )
                .clicked();
            if (go || enter) && !f.scanning() && !self.scan_range.trim().is_empty() {
                match discover::parse_range(&self.scan_range) {
                    Ok(hosts) => {
                        f.scan(Some(hosts));
                        range_error = Some(None);
                    }
                    Err(e) => range_error = Some(Some(e)),
                }
            }
        });
        // Some(new error, or None when the scan started); an emptied field clears it too.
        if let Some(e) = range_error {
            self.range_error = e;
        } else if self.scan_range.trim().is_empty() {
            self.range_error = None;
        }
        if let Some(e) = &self.range_error {
            ui.colored_label(Color32::from_rgb(255, 140, 120), e);
        }
        if let Some(p) = f.problem() {
            ui.colored_label(Color32::from_rgb(255, 140, 120), p);
        }
        clicked
    }

    /// Fill in a device found on the network (and its user, if it was added before). Never
    /// signs in: the user still enters the password and presses Connect.
    fn fill_found(&mut self, d: &discover::Found) {
        self.error = None;
        self.notice = None;
        self.offer = None;
        self.host = d.host.to_string();
        self.port = d.port.to_string();
        if let Some(k) = self
            .devices
            .iter()
            .find(|k| k.host == self.host && k.port == d.port)
        {
            self.user = k.user.clone();
            self.channels = k.channels.clone();
        }
        self.password.clear();
        self.auto = false;
        self.focus_password = true;
    }

    /// Draw the form. Returns an event once sign-in succeeded.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        rt: &tokio::runtime::Handle,
        repaint: &pipeline::Repaint,
    ) -> Option<LoginEvent> {
        // Search the network in the Add device window, and on the full-screen form at
        // first run (nothing remembered to pick from instead).
        let first_run = !self.auto && self.devices.is_empty() && self.saved.host.is_empty();
        if (self.compact || first_run) && self.finder.is_none() {
            self.finder = Some(Finder::start(
                rt,
                repaint.clone(),
                self.offline || discover::fake_enabled(),
            ));
        }
        if let Some(f) = &mut self.finder {
            f.poll();
        }
        let event = self.poll(rt, repaint);
        // Edited to another device or user: the offer (and the password it keeps) goes.
        if self
            .offer
            .as_ref()
            .is_some_and(|o| !o.applies(&self.host, &self.port, &self.user))
        {
            self.offer = None;
        }
        let busy = self.pending.is_some();
        let pw_hint = if self.matches_saved() { "saved" } else { "" };
        self.draw(ui, rt, repaint, busy, pw_hint);
        event
    }

    /// The form's work that isn't drawing: start a sign-in that was waiting for the form
    /// to open, and take the result of the one under way. The app also calls this while
    /// its window is hidden, where `show` never runs. Returns an event once sign-in
    /// succeeded.
    pub fn poll(
        &mut self,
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
                Ok(Ok(session)) if self.exception_withdrawn(&session) => {
                    // Remove exception while it signed in: it went unencrypted on a
                    // permission it no longer has. End it and ask, as on a refusal.
                    self.pending = None;
                    let g = session.guard.clone();
                    rt.spawn(async move { g.disconnect().await });
                    self.offer = self.attempt.take().map(UnencryptedOffer::from_attempt);
                    self.error = Some(
                        "This device didn't encrypt the connection, and its exception was \
                         removed meanwhile, so nvrlink disconnected it."
                            .into(),
                    );
                    self.focus_password = true;
                }
                Ok(Ok(session)) => {
                    let remembered = session.remembered(self.channels.trim());
                    self.pending = None;
                    self.attempt = None;
                    // A new password typed for the saved device replaces the saved one
                    // (other devices keep theirs).
                    if !self.using_saved
                        && self.saved.saved_password
                        && self.saved.host == session.host.to_string()
                        && self.saved.port == session.port
                    {
                        self.saved.forget_password();
                    }
                    event = Some(LoginEvent::SignedIn {
                        session,
                        remembered,
                        remember: self.remember,
                        remember_unencrypted: self.remember_unencrypted,
                    });
                }
                Ok(Err(e)) => {
                    self.pending = None;
                    let attempt = self.attempt.take();
                    if e.kind == ErrorKind::Unencrypted {
                        self.offer = attempt.map(UnencryptedOffer::from_attempt);
                    }
                    if e.rejected() && self.using_saved {
                        // The saved password no longer works: delete it.
                        self.saved.forget_password();
                        self.saved_password_gone();
                    }
                    self.error = Some(e.msg);
                    self.focus_password = true;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.attempt = None;
                    self.error = Some("Sign-in was interrupted; try again".into());
                }
            }
        }
        event
    }

    /// The form's widgets (see `show`, which has taken any sign-in result first).
    fn draw(
        &mut self,
        ui: &mut egui::Ui,
        rt: &tokio::runtime::Handle,
        repaint: &pipeline::Repaint,
        busy: bool,
        pw_hint: &str,
    ) {
        ui.with_layout(Layout::top_down(Align::Center), |ui| {
            if self.compact {
                ui.weak("The address of an NVR or camera on your network");
                ui.add_space(8.0);
            } else {
                ui.add_space((ui.available_height() * 0.18).max(16.0));
                ui.heading(RichText::new("nvrlink").size(28.0));
                ui.weak("Sign in to your NVR or camera");
                ui.add_space(16.0);
            }
            let width = 300.0_f32.min(ui.available_width() - 32.0);
            let mut submit = false;
            let mut offer_choice = OfferChoice::None;
            let mut picked = None;
            let mut forget = None;
            let mut found = None;
            ui.allocate_ui(vec2(width, 0.0), |ui| {
                if self.finder.is_some() {
                    ui.add_enabled_ui(!busy, |ui| found = self.network_list(ui, width));
                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(6.0);
                }
                if !self.devices.is_empty() {
                    ui.add_enabled_ui(!busy, |ui| {
                        ui.label(RichText::new("Your devices").strong());
                        for (i, d) in self.devices.iter().enumerate() {
                            ui.horizontal(|ui| {
                                let current = d.same_device(&self.saved);
                                let text = if d.saved_password {
                                    format!("{} · password saved", d.title())
                                } else {
                                    d.title()
                                };
                                if ui
                                    .add_sized(
                                        [width - 30.0, 24.0],
                                        egui::Button::selectable(current, text),
                                    )
                                    .on_hover_text(if d.saved_password {
                                        "Connect (password saved)"
                                    } else {
                                        "Fill in this device's details"
                                    })
                                    .clicked()
                                {
                                    picked = Some(d.clone());
                                }
                                if ui
                                    .small_button("×")
                                    .on_hover_text("Forget this device and its saved password")
                                    .clicked()
                                {
                                    forget = Some(i);
                                }
                            });
                        }
                    });
                    ui.add_space(6.0);
                    ui.separator();
                    ui.weak("Or enter a device:");
                    ui.add_space(6.0);
                }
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
                if !busy {
                    offer_choice = self.offer_box(ui);
                }
                ui.add_space(12.0);
                ui.weak(if self.remember {
                    "The password is stored only in your system keychain, and deleted on \
                     sign-out or after 14 days without a sign-in."
                } else {
                    "The password is kept in memory only and never saved."
                });
            });
            if let Some(i) = forget {
                let d = self.devices.remove(i);
                // Whatever its flag says, as on Remove device (see `forget_device`). Fake
                // devices (offline) have no keychain entry to touch.
                if !self.offline {
                    keychain_forget(&d);
                }
                if d.same_device(&self.saved) {
                    self.saved.saved_password = false;
                }
            }
            if let Some(d) = picked {
                self.pick(d);
            }
            if let Some(d) = found {
                self.fill_found(&d);
            }
            match offer_choice {
                OfferChoice::Connect if !busy => {
                    let offer = self.offer.take();
                    self.start(rt, repaint.clone(), offer);
                }
                OfferChoice::Cancel => self.offer = None,
                _ => {}
            }
            if submit && !busy {
                self.offer = None;
                self.submit(rt, repaint.clone());
            }
        });
    }
}

/// What the user did with the offer to connect without encryption.
enum OfferChoice {
    None,
    Connect,
    Cancel,
}

/// The "not encrypted" orange, as on the tiles.
const WARNING: Color32 = Color32::from_rgb(255, 180, 90);

/// Turn a connection error into something a person can act on, and say what kind it is.
fn friendly_error(e: &anyhow::Error) -> SignInError {
    let msg = format!("{e:#}");
    let lower = msg.to_lowercase();
    if lower.contains("timed out connecting") || lower.contains("could not connect") {
        SignInError::other(
            "Can't reach the device. Check the address and port, and that this computer can \
             reach it.",
        )
    } else if e.downcast_ref::<pipeline::Unencrypted>().is_some() {
        SignInError {
            msg: "This device won't agree to an encrypted connection, so nvrlink stopped \
                  before sending your password."
                .into(),
            kind: ErrorKind::Unencrypted,
        }
    } else if e.downcast_ref::<pipeline::Rejected>().is_some() {
        SignInError {
            msg: "Sign-in failed: wrong user or password. (Reolink devices lock the account \
                  for a while after several wrong attempts.)"
                .into(),
            kind: ErrorKind::Rejected,
        }
    } else {
        SignInError::other(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_in_errors_say_what_kind_they_are() {
        let rejected = anyhow::Error::new(bc::Error::CameraLoginFail).context(pipeline::Rejected);
        assert_eq!(friendly_error(&rejected).kind, ErrorKind::Rejected);
        let dropped =
            anyhow::Error::new(bc::Error::DroppedConnection).context("sign-in did not complete");
        assert_eq!(friendly_error(&dropped).kind, ErrorKind::Other);
        let weak = anyhow::Error::new(bc::Error::WeakEncryption(bc::bc_protocol::Encryption::None))
            .context(pipeline::Unencrypted);
        let e = friendly_error(&weak);
        assert_eq!(e.kind, ErrorKind::Unencrypted);
        assert!(e.msg.contains("encrypt"), "{}", e.msg);
        // Only a rejection means the password is wrong (and gets deleted).
        assert!(!e.rejected() && friendly_error(&rejected).rejected());
    }

    fn excepted(host: &str, port: u16) -> Remembered {
        Remembered {
            host: host.into(),
            port,
            allow_unencrypted: true,
            ..Default::default()
        }
    }

    #[test]
    fn an_old_device_list_loads_without_exceptions() {
        let old = r#"{"host":"192.0.2.10","port":9000,"user":"admin","channels":""}"#;
        let r: Remembered = serde_json::from_str(old).unwrap();
        assert!(!r.allow_unencrypted);
    }

    #[test]
    fn an_exception_is_for_that_address_and_port_only() {
        let known = vec![
            excepted("192.0.2.25", 9000),
            dev("192.0.2.10", "admin", false, 1),
        ];
        assert!(allows_unencrypted(false, &known, "192.0.2.25", 9000));
        assert!(!allows_unencrypted(false, &known, "192.0.2.25", 9001));
        assert!(!allows_unencrypted(false, &known, "192.0.2.26", 9000));
        assert!(!allows_unencrypted(false, &known, "192.0.2.10", 9000));
        // --allow-unencrypted: every device, this run.
        assert!(allows_unencrypted(true, &known, "192.0.2.10", 9000));
        assert!(allows_unencrypted(true, &[], "192.0.2.99", 9000));
    }

    #[test]
    fn upsert_keeps_the_exception_when_signing_in_again() {
        let mut devices = vec![excepted("192.0.2.25", 9000)];
        let again = dev("192.0.2.25", "admin", false, 5);
        upsert(&mut devices, again, |_| false, &mut |_| {});
        assert!(devices[0].allow_unencrypted);
        assert_eq!(devices[0].last_sign_in, 5);
    }

    #[test]
    fn removing_a_device_drops_its_exception() {
        let mut devices = vec![excepted("192.0.2.25", 9000), excepted("192.0.2.26", 9000)];
        let mut last = Some(excepted("192.0.2.25", 9000));
        forget_device(
            &mut devices,
            &mut last,
            |r| r.host == "192.0.2.25",
            &mut |_| {},
        );
        assert!(!allows_unencrypted(false, &devices, "192.0.2.25", 9000));
        assert!(allows_unencrypted(false, &devices, "192.0.2.26", 9000));
    }

    #[test]
    fn forgetting_an_exception_clears_only_that_device_in_both_copies() {
        let mut other_port = excepted("192.0.2.25", 8000);
        other_port.label = "other".into();
        let mut devices = vec![
            excepted("192.0.2.25", 9000),
            other_port,
            excepted("192.0.2.26", 9000),
        ];
        let mut last = Some(excepted("192.0.2.25", 9000));
        forget_unencrypted(&mut devices, &mut last, |r| {
            r.host == "192.0.2.25" && r.port == 9000
        });
        assert!(!devices[0].allow_unencrypted);
        assert!(devices[1].allow_unencrypted && devices[2].allow_unencrypted);
        assert!(!last.unwrap().allow_unencrypted);
    }

    #[test]
    fn the_offer_applies_while_the_form_names_the_same_device_and_user() {
        let offer = UnencryptedOffer::from_attempt(Attempt {
            host: "192.0.2.26".into(),
            port: 9000,
            user: "admin".into(),
            password: Arc::new("pw".into()),
            using_saved: false,
            via_exception: false,
        });
        assert!(offer.applies("192.0.2.26", "9000", "admin"));
        // A password typed after the refusal is the one used.
        let mut f = LoginForm::new(Remembered::default(), opts_strict());
        assert_eq!(
            f.kept_password(Some(&offer)).as_deref().map(String::as_str),
            Some("pw")
        );
        f.password = "typed".into();
        assert!(f.kept_password(Some(&offer)).is_none());
        assert!(offer.applies(" 192.0.2.26 ", " 9000", "admin "));
        assert!(!offer.applies("192.0.2.27", "9000", "admin"));
        assert!(!offer.applies("192.0.2.26", "9001", "admin"));
        assert!(!offer.applies("192.0.2.26", "x", "admin"));
        assert!(!offer.applies("192.0.2.26", "9000", "viewer"));
        assert!(!offer.remember, "Remember starts unticked");
    }

    #[test]
    fn a_background_refusal_offers_without_a_kept_password() {
        let opts = ConnectOpts {
            stream: StreamKind::Sub,
            allow_weak: false,
        };
        let f = LoginForm::new(dev("192.0.2.26", "admin", true, creds::now_secs()), opts)
            .with_error("refused")
            .with_unencrypted_offer();
        let o = f.offer.as_ref().expect("offered");
        assert!(o.password.is_none() && o.applies("192.0.2.26", "9000", "admin"));
        // The saved password is still there for the retry, but nothing signs in by itself.
        assert!(f.matches_saved() && !f.auto);
    }

    #[test]
    fn the_form_allows_weak_only_for_an_excepted_device() {
        let opts = ConnectOpts {
            stream: StreamKind::Sub,
            allow_weak: false,
        };
        let known = vec![
            excepted("192.0.2.25", 9000),
            dev("192.0.2.10", "admin", false, 1),
        ];
        let mut known = known;
        let mut f = LoginForm::new(Remembered::default(), opts);
        f.set_exceptions(&known);
        assert!(f.allow_weak_for("192.0.2.25", 9000));
        assert!(!f.allow_weak_for("192.0.2.10", 9000));
        assert!(!f.allow_weak_for("192.0.2.25", 8000));
        // Remove exception while the form is open: the next frame's list applies.
        forget_unencrypted(&mut known, &mut None, |r| r.host == "192.0.2.25");
        f.set_exceptions(&known);
        assert!(!f.allow_weak_for("192.0.2.25", 9000));
    }

    #[test]
    fn a_stale_copy_never_brings_a_removed_exception_back() {
        // A sign-in started with the exception (its copy says allowed) …
        let mut devices = vec![excepted("192.0.2.25", 9000)];
        let stale = devices[0].clone();
        // … the user removes it meanwhile, and then the sign-in completes.
        forget_unencrypted(&mut devices, &mut None, |r| r.host == "192.0.2.25");
        upsert(&mut devices, stale.clone(), |_| false, &mut |_| {});
        assert!(!devices[0].allow_unencrypted);
        // Nor does a copy of a device not in the list add one.
        let mut empty = Vec::new();
        upsert(&mut empty, stale, |_| false, &mut |_| {});
        assert!(!empty[0].allow_unencrypted);
        // Only Remember for this device does, for that device alone.
        devices.push(dev("192.0.2.10", "admin", false, 1));
        remember_unencrypted(&mut devices, "192.0.2.25", 9000);
        assert!(devices[0].allow_unencrypted && !devices[1].allow_unencrypted);
    }

    #[test]
    fn a_withdrawn_exception_ends_unencrypted_sessions_and_tightens_encrypted_ones() {
        use bc::bc_protocol::Encryption;
        assert_eq!(recheck(true, Some(Encryption::None)), Recheck::Keep);
        assert_eq!(
            recheck(false, Some(Encryption::FullAes)),
            Recheck::RequireAes
        );
        assert_eq!(recheck(false, Some(Encryption::Aes)), Recheck::RequireAes);
        assert_eq!(recheck(false, Some(Encryption::BcEncrypt)), Recheck::Refuse);
        assert_eq!(recheck(false, Some(Encryption::None)), Recheck::Refuse);
        assert_eq!(recheck(false, None), Recheck::Refuse);
    }

    fn opts_strict() -> ConnectOpts {
        ConnectOpts {
            stream: StreamKind::Sub,
            allow_weak: false,
        }
    }

    fn dev(host: &str, user: &str, saved: bool, last_sign_in: u64) -> Remembered {
        Remembered {
            host: host.into(),
            user: user.into(),
            saved_password: saved,
            last_sign_in,
            ..Default::default()
        }
    }

    /// A fake keychain: records the accounts it was asked to delete.
    fn recorder(deleted: &mut Vec<String>) -> impl FnMut(&Remembered) + '_ {
        |r| deleted.push(format!("{}@{}:{}", r.user, r.host, r.port))
    }

    const DAY: u64 = 24 * 60 * 60;

    #[test]
    fn a_found_device_matches_an_added_one_by_address_and_port() {
        let opts = ConnectOpts {
            stream: StreamKind::Sub,
            allow_weak: false,
        };
        let mut other_port = dev("192.0.2.10", "viewer", false, 1);
        other_port.port = 8000;
        let mut f = LoginForm::new(Remembered::default(), opts)
            .with_devices(vec![other_port, dev("192.0.2.11", "admin", false, 1)])
            .with_added(&[dev("192.0.2.11", "admin", false, 1)]);
        let found = |last, port| discover::Found {
            host: std::net::Ipv4Addr::new(192, 0, 2, last),
            port,
            name: String::new(),
            kind: discover::Kind::Unknown,
            searched: false,
        };
        f.fill_found(&found(10, 9000));
        assert_ne!(
            f.user, "viewer",
            "same address, another port: another device"
        );
        f.fill_found(&found(11, 9000));
        assert_eq!(f.user, "admin");
        assert!(f.added.contains(&("192.0.2.11".to_owned(), 9000)));
        assert!(!f.added.contains(&("192.0.2.11".to_owned(), 8000)));
    }

    #[test]
    fn every_expired_device_loses_its_saved_password() {
        let now = 100 * DAY;
        let mut devs = vec![
            dev("192.0.2.10", "admin", true, now - DAY),
            dev("192.0.2.11", "admin", true, now - 15 * DAY),
            dev("192.0.2.12", "viewer", true, now - 30 * DAY),
            dev("192.0.2.13", "admin", false, now - 30 * DAY),
        ];
        let mut deleted = Vec::new();
        expire_saved(&mut devs, now, &mut recorder(&mut deleted));
        assert_eq!(deleted, ["admin@192.0.2.11:9000", "viewer@192.0.2.12:9000"]);
        let saved: Vec<bool> = devs.iter().map(|d| d.saved_password).collect();
        assert_eq!(saved, [true, false, false, false]);
    }

    #[test]
    fn a_rejected_saved_password_is_no_longer_listed_as_saved() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let devs = vec![
            dev("192.0.2.10", "admin", true, 1),
            dev("192.0.2.11", "admin", true, 1),
        ];
        // `saved_password` off on the form's copy: nothing is deleted from a real keychain.
        let mut f = LoginForm::new(
            dev("192.0.2.11", "admin", false, 1),
            ConnectOpts {
                stream: StreamKind::Sub,
                allow_weak: false,
            },
        )
        .with_devices(devs);
        let (tx, rx) = channel();
        let rejected = anyhow::Error::new(bc::Error::CameraLoginFail).context(pipeline::Rejected);
        tx.send(Err(friendly_error(&rejected))).unwrap();
        (f.pending, f.using_saved) = (Some(rx), true);
        // What the app calls while its window is hidden.
        assert!(f.poll(rt.handle(), &(Arc::new(|| {}) as _)).is_none());
        let saved: Vec<bool> = f.devices().iter().map(|d| d.saved_password).collect();
        assert_eq!(saved, [true, false]);
    }

    #[test]
    fn sign_out_deletes_only_that_devices_password() {
        let mut devs = vec![
            dev("192.0.2.10", "admin", true, 1),
            dev("192.0.2.11", "admin", true, 1),
        ];
        let mut last = Some(dev("192.0.2.11", "admin", true, 1));
        let mut deleted = Vec::new();
        let target = dev("192.0.2.11", "admin", false, 0);
        forget_saved_password(
            &mut devs,
            &mut last,
            |r| r.same_device(&target),
            &mut recorder(&mut deleted),
        );
        // Listed and last connection are one keychain entry; deleting it twice is harmless.
        assert!(deleted.iter().all(|a| a == "admin@192.0.2.11:9000"));
        assert!(!deleted.is_empty());
        assert!(
            devs[0].saved_password,
            "the other device keeps its password"
        );
        assert!(!devs[1].saved_password);
        assert_eq!(devs.len(), 2, "signing out keeps the device listed");
        assert!(!last.unwrap().saved_password);
    }

    #[test]
    fn a_rejection_on_another_device_leaves_the_last_connection_alone() {
        let mut devs = vec![
            dev("192.0.2.10", "admin", true, 1),
            dev("192.0.2.11", "admin", true, 1),
        ];
        let mut last = Some(dev("192.0.2.10", "admin", true, 1));
        let mut deleted = Vec::new();
        let target = dev("192.0.2.11", "admin", false, 0);
        forget_saved_password(
            &mut devs,
            &mut last,
            |r| r.same_device(&target),
            &mut recorder(&mut deleted),
        );
        assert_eq!(deleted, ["admin@192.0.2.11:9000"]);
        assert!(last.unwrap().saved_password);
        assert!(devs[0].saved_password);
    }

    #[test]
    fn removing_a_device_drops_it_from_the_list_and_the_last_connection() {
        let mut devs = vec![
            dev("192.0.2.10", "admin", false, 1),
            dev("192.0.2.11", "admin", false, 1),
        ];
        let mut last = Some(dev("192.0.2.10", "admin", false, 1));
        let target = dev("192.0.2.10", "admin", false, 0);
        let mut deleted = Vec::new();
        forget_device(
            &mut devs,
            &mut last,
            |r| r.same_device(&target),
            &mut recorder(&mut deleted),
        );
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].host, "192.0.2.11");
        assert_eq!(last.unwrap().host, "192.0.2.11");
        // Its keychain entry goes even though no password was flagged as saved; the
        // listed device and the last connection share it, so it's deleted once.
        assert_eq!(deleted, ["admin@192.0.2.10:9000"]);

        // Removing the last one leaves no last connection to prefill the form with.
        let mut last = Some(dev("192.0.2.11", "admin", false, 1));
        let target = dev("192.0.2.11", "admin", false, 0);
        let mut deleted = Vec::new();
        forget_device(
            &mut devs,
            &mut last,
            |r| r.same_device(&target),
            &mut recorder(&mut deleted),
        );
        assert!(devs.is_empty());
        assert!(last.is_none());
        assert_eq!(deleted, ["admin@192.0.2.11:9000"]);
    }

    #[test]
    fn removing_a_device_also_deletes_a_stale_last_connections_entry() {
        let mut devs = vec![dev("192.0.2.10", "admin", true, 1)];
        // The last connection was the same device under another user.
        let mut last = Some(dev("192.0.2.10", "viewer", true, 1));
        let target = dev("192.0.2.10", "admin", false, 0);
        let mut deleted = Vec::new();
        forget_device(
            &mut devs,
            &mut last,
            |r| r.same_device(&target),
            &mut recorder(&mut deleted),
        );
        assert_eq!(deleted, ["admin@192.0.2.10:9000", "viewer@192.0.2.10:9000"]);
    }

    #[test]
    fn upsert_as_another_user_deletes_the_old_users_entry() {
        let mut devs = vec![dev("192.0.2.10", "admin", true, 1)];
        let mut deleted = Vec::new();
        upsert(
            &mut devs,
            dev("192.0.2.10", "viewer", true, 2),
            |_| false,
            &mut recorder(&mut deleted),
        );
        assert_eq!(deleted, ["admin@192.0.2.10:9000"]);
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].user, "viewer");
    }

    #[test]
    fn upsert_deletes_the_entry_of_a_device_pushed_off_the_list() {
        let mut devs: Vec<Remembered> = (0..MAX_DEVICES)
            .map(|i| dev(&format!("192.0.2.{}", 10 + i), "admin", true, 1))
            .collect();
        let mut deleted = Vec::new();
        upsert(
            &mut devs,
            dev("192.0.2.100", "admin", true, 2),
            |_| false,
            &mut recorder(&mut deleted),
        );
        assert_eq!(devs.len(), MAX_DEVICES);
        assert_eq!(devs[0].host, "192.0.2.100");
        let oldest = format!("admin@192.0.2.{}:9000", 10 + MAX_DEVICES - 1);
        assert_eq!(deleted, [oldest]);
    }

    #[test]
    fn upsert_keeps_a_signed_in_device_and_drops_the_oldest_signed_out_one() {
        let mut devs: Vec<Remembered> = (0..MAX_DEVICES)
            .map(|i| dev(&format!("192.0.2.{}", 10 + i), "admin", true, 1))
            .collect();
        let oldest = devs[MAX_DEVICES - 1].clone();
        let next = devs[MAX_DEVICES - 2].clone();
        let mut deleted = Vec::new();
        upsert(
            &mut devs,
            dev("192.0.2.100", "admin", true, 2),
            |d| d.same_device(&oldest),
            &mut recorder(&mut deleted),
        );
        assert_eq!(devs.len(), MAX_DEVICES);
        // Still listed, so sign-out and expiry find its saved password.
        assert!(devs.iter().any(|d| d.same_device(&oldest)));
        assert_eq!(deleted, [format!("admin@{}:9000", next.host)]);
    }

    #[test]
    fn upsert_grows_past_the_cap_when_every_device_is_signed_in() {
        let mut devs: Vec<Remembered> = (0..MAX_DEVICES)
            .map(|i| dev(&format!("192.0.2.{}", 10 + i), "admin", true, 1))
            .collect();
        let mut deleted = Vec::new();
        upsert(
            &mut devs,
            dev("192.0.2.100", "admin", true, 2),
            |_| true,
            &mut recorder(&mut deleted),
        );
        assert_eq!(devs.len(), MAX_DEVICES + 1);
        assert!(deleted.is_empty(), "{deleted:?}");
    }

    #[test]
    fn upsert_moves_the_device_first_and_keeps_what_it_knew() {
        let mut devs = vec![
            dev("192.0.2.10", "admin", false, 1),
            Remembered {
                label: "Recorder".into(),
                channel_count: 8,
                ..dev("192.0.2.11", "admin", false, 1)
            },
        ];
        let mut deleted = Vec::new();
        upsert(
            &mut devs,
            dev("192.0.2.11", "admin", true, 2),
            |_| false,
            &mut recorder(&mut deleted),
        );
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].host, "192.0.2.11");
        assert_eq!(devs[0].label, "Recorder");
        assert_eq!(devs[0].channel_count, 8);
        assert!(devs[0].saved_password);
        assert_eq!(devs[0].last_sign_in, 2);
        // A new name and count win over the old ones.
        upsert(
            &mut devs,
            Remembered {
                label: "NVR".into(),
                channel_count: 4,
                ..dev("192.0.2.11", "admin", true, 3)
            },
            |_| false,
            &mut recorder(&mut deleted),
        );
        assert_eq!((devs[0].label.as_str(), devs[0].channel_count), ("NVR", 4));
        assert!(deleted.is_empty(), "the same user keeps its keychain entry");
    }
}
