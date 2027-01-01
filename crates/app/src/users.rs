//! The users of a signed-in device, for Settings → Devices → Users…
//!
//! Read only once the user opens the list. Changes go one at a time, and the list then shows
//! what the device has. The rules for a change, and the list that is sent for it, are in
//! [`bc::bc_protocol::UserChange`]: the signed-in user is never changed, because the saved
//! password and the open connection would stop working.
//!
//! The limits of a password follow reolink_aio (MIT), which was used as a protocol reference.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use bc::bc::xml::User;
use bc::bc_protocol::{Error, LEVEL_ADMIN, LEVEL_USER, UserChange, own_entry};
use eframe::egui;

use crate::pipeline::{self, LiveOpts, Repaint};

/// What a device takes as a password. With others, some of its ways to sign in fail.
const PASSWORD_MAX: usize = 31;
const PASSWORD_SIGNS: &str = "@$*~_-+=!?.,:;'()[]";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Person {
    pub name: String,
    pub level: u8,
    /// The one signed in here.
    pub own: bool,
}

impl Person {
    pub fn level_text(&self) -> String {
        match self.level {
            LEVEL_ADMIN => "Administrator".into(),
            LEVEL_USER => "User".into(),
            n => format!("Level {n}"),
        }
    }
}

/// What the device says about its users.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct List {
    pub people: Vec<Person>,
    /// The signed-in user is an administrator, so they can be changed.
    pub may_change: bool,
}

impl List {
    fn new(users: &[User], own: &str, read_only: bool) -> Self {
        let own = own_entry(users, own);
        Self {
            people: users
                .iter()
                .map(|u| Person {
                    name: u.user_name.clone(),
                    level: u.user_level,
                    own: own.is_some_and(|o| std::ptr::eq(o, u)),
                })
                .collect(),
            may_change: !read_only && own.is_some_and(|o| o.user_level == LEVEL_ADMIN),
        }
    }
}

/// What is known about one device's users.
#[derive(Clone, Debug, Default)]
pub struct State {
    /// None: not answered yet.
    pub list: Option<Result<List, String>>,
    /// A change is on its way.
    pub busy: bool,
    /// How the last change went.
    pub outcome: Option<Result<String, String>>,
    /// The outcome hasn't been on the page yet.
    unseen: bool,
}

/// An imaginary device (screenshots and tests), which does as it is told.
#[derive(Clone)]
pub struct Sample {
    users: Arc<Mutex<Vec<User>>>,
    /// It refuses every change.
    refuses: bool,
}

const SAMPLE_USER: &str = "admin";

/// The imaginary devices: `NVRLINK_FAKE_VIEWER=1` for a login that may only look, and
/// `NVRLINK_FAKE_USERS=refuses` for a device that takes no change.
pub fn sample() -> Source {
    let is = |k: &str, v: &str| std::env::var(k).is_ok_and(|x| x == v);
    Source::Sample(Sample::new(
        is("NVRLINK_FAKE_VIEWER", "1"),
        is("NVRLINK_FAKE_USERS", "refuses"),
    ))
}

impl Sample {
    fn new(viewer: bool, refuses: bool) -> Self {
        let user = |name: &str, level| User {
            user_name: name.into(),
            user_level: level,
            user_set_state: "none".into(),
            ..Default::default()
        };
        let own = if viewer { LEVEL_USER } else { LEVEL_ADMIN };
        let users = vec![
            user(SAMPLE_USER, own),
            user("anna", LEVEL_ADMIN),
            user("guest", LEVEL_USER),
        ];
        Self {
            users: Arc::new(Mutex::new(users)),
            refuses,
        }
    }

    /// Take the list as a device would.
    fn change(&self, change: &UserChange) -> Result<(), Error> {
        let mut users = self.users.lock().unwrap();
        let mut sent = change.apply(&users, SAMPLE_USER)?;
        if self.refuses {
            return Err(Error::CameraServiceUnavailable { id: 59, code: 400 });
        }
        sent.retain(|u| u.user_set_state != "delete");
        for u in &mut sent {
            u.user_set_state = "none".into();
            u.password = None;
        }
        *users = sent;
        Ok(())
    }
}

/// Where the users are.
#[derive(Clone)]
pub enum Source {
    Device(LiveOpts),
    Sample(Sample),
}

impl Source {
    async fn read(&self) -> anyhow::Result<List> {
        match self {
            Source::Device(o) => {
                let cam = pipeline::connect(o).await?;
                let users = cam.get_users().await?.user_list.unwrap_or_default();
                Ok(List::new(&users, &o.user, cam.users_read_only().await))
            }
            Source::Sample(s) => Ok(List::new(&s.users.lock().unwrap(), SAMPLE_USER, false)),
        }
    }

    async fn change(&self, change: &UserChange) -> anyhow::Result<()> {
        match self {
            Source::Device(o) => {
                let cam = pipeline::connect(o).await?;
                cam.change_user(change).await?;
            }
            Source::Sample(s) => s.change(change)?,
        }
        Ok(())
    }
}

/// `e` for the page.
fn explain(e: &anyhow::Error) -> String {
    match e.downcast_ref::<Error>() {
        Some(Error::CameraServiceUnavailable { code, .. }) => {
            format!("the device refused it (code {code})")
        }
        Some(Error::Timeout(_)) => "the device didn't answer".into(),
        _ => format!("{e:#}"),
    }
}

fn done(change: &UserChange) -> String {
    match change {
        UserChange::Add { name, .. } => format!("{name} was added."),
        UserChange::Password { name, .. } => format!("{name} has a new password."),
        UserChange::Delete { name } => format!("{name} was deleted."),
    }
}

/// What the form is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Task {
    Add,
    /// A new password for this user.
    Password(String),
}

/// A user being added, or a password being changed.
pub struct Form {
    /// The device's key prefix.
    pub prefix: String,
    pub task: Task,
    pub name: String,
    pub admin: bool,
    pub password: String,
    pub again: String,
    /// Show the passwords as typed.
    pub show: bool,
}

impl Form {
    fn new(prefix: &str, task: Task) -> Self {
        Self {
            prefix: prefix.to_owned(),
            task,
            name: String::new(),
            admin: false,
            password: String::new(),
            again: String::new(),
            show: false,
        }
    }

    /// Why it can't be sent yet; an empty text while something is still to be filled in.
    pub fn problem(&self) -> Option<String> {
        let odd = |c: char| !c.is_ascii_alphanumeric() && !PASSWORD_SIGNS.contains(c);
        if self.password.chars().any(odd) {
            return Some(format!(
                "A password can have the letters a to z and A to Z, digits, and {PASSWORD_SIGNS}"
            ));
        }
        if self.password.len() > PASSWORD_MAX {
            return Some(format!(
                "A password can have up to {PASSWORD_MAX} characters."
            ));
        }
        if !self.again.is_empty() && !self.password.starts_with(&self.again) {
            return Some("The two passwords are not the same.".into());
        }
        let named = self.task != Task::Add || !self.name.trim().is_empty();
        (!named || self.password.is_empty() || self.again != self.password).then(String::new)
    }

    /// The change it asks for. The passwords are moved out of it.
    fn take(mut self) -> UserChange {
        let password = std::mem::take(&mut self.password);
        match self.task {
            Task::Add => {
                let level = if self.admin { LEVEL_ADMIN } else { LEVEL_USER };
                UserChange::add(self.name.trim(), password, level)
            }
            Task::Password(name) => UserChange::password(name, password),
        }
    }
}

struct Opened {
    source: Source,
    state: Arc<Mutex<State>>,
}

/// The devices whose users are shown, by the device's key prefix, while the page is open.
#[derive(Default)]
pub struct Users {
    opened: HashMap<String, Opened>,
    /// One at a time for all devices.
    pub form: Option<Form>,
}

impl Users {
    /// None: the list isn't open.
    pub fn get(&self, prefix: &str) -> Option<State> {
        Some(self.opened.get(prefix)?.state.lock().unwrap().clone())
    }

    pub fn is_empty(&self) -> bool {
        self.opened.is_empty()
    }

    /// The page shows how the last change of `prefix` went.
    pub fn seen(&self, prefix: &str) {
        if let Some(o) = self.opened.get(prefix) {
            o.state.lock().unwrap().unseen = false;
        }
    }

    /// Show the users of the device `prefix`, and ask it for them. Not while one of them is
    /// being changed: that ends with the list too.
    pub fn open(
        &mut self,
        rt: &tokio::runtime::Handle,
        repaint: &Repaint,
        prefix: &str,
        source: Source,
    ) {
        if self.get(prefix).is_some_and(|s| s.busy) {
            return;
        }
        let state = Arc::new(Mutex::new(State::default()));
        let opened = Opened {
            source: source.clone(),
            state: state.clone(),
        };
        self.opened.insert(prefix.to_owned(), opened);
        let repaint = repaint.clone();
        rt.spawn(async move {
            let list = source.read().await.map_err(|e| explain(&e));
            state.lock().unwrap().list = Some(list);
            repaint();
        });
    }

    /// Close the list of `prefix`, unless one of its users is being changed.
    pub fn close(&mut self, ctx: &egui::Context, prefix: &str) {
        if !self.get(prefix).is_some_and(|s| s.busy) {
            self.retain(ctx, |p| p != prefix);
        }
    }

    /// The page was left: close the form, and every list but those with a change whose
    /// outcome is still to be told.
    pub fn leave(&mut self, ctx: &egui::Context) {
        if self.form.is_some() {
            self.close_form(ctx);
        }
        self.opened.retain(|_, o| {
            let s = o.state.lock().unwrap();
            s.busy || s.unseen
        });
    }

    /// Show only the devices that `keep` names.
    pub fn retain(&mut self, ctx: &egui::Context, keep: impl Fn(&str) -> bool) {
        self.opened.retain(|p, _| keep(p));
        if self.form.as_ref().is_some_and(|f| !keep(&f.prefix)) {
            self.close_form(ctx);
        }
    }

    pub fn open_form(&mut self, ctx: &egui::Context, prefix: &str, task: Task) {
        self.close_form(ctx);
        self.form = Some(Form::new(prefix, task));
    }

    /// Drop the form, and what egui keeps of its password fields to undo typing.
    pub fn close_form(&mut self, ctx: &egui::Context) -> Option<Form> {
        for id in password_ids() {
            ctx.data_mut(|d| d.remove::<egui::text_edit::TextEditState>(id));
        }
        self.form.take()
    }

    /// Send what the form asks for, if it is complete.
    pub fn send_form(
        &mut self,
        ctx: &egui::Context,
        rt: &tokio::runtime::Handle,
        repaint: &Repaint,
    ) {
        if self.form.as_ref().is_none_or(|f| f.problem().is_some()) {
            return;
        }
        let Some(form) = self.close_form(ctx) else {
            return;
        };
        let prefix = form.prefix.clone();
        self.change(rt, repaint, &prefix, form.take());
    }

    /// Make `change` on the device `prefix`. Deleting: the user has said yes. Nothing is sent
    /// while an earlier change is under way.
    pub fn change(
        &mut self,
        rt: &tokio::runtime::Handle,
        repaint: &Repaint,
        prefix: &str,
        change: UserChange,
    ) {
        let Some(o) = self.opened.get(prefix) else {
            return;
        };
        {
            let mut state = o.state.lock().unwrap();
            if state.busy {
                return;
            }
            state.busy = true;
            state.outcome = None;
        }
        let (source, state, repaint) = (o.source.clone(), o.state.clone(), repaint.clone());
        rt.spawn(async move {
            let outcome = match source.change(&change).await {
                Ok(()) => Ok(done(&change)),
                Err(e) => Err(explain(&e)),
            };
            drop(change);
            // Whatever came of it: what the device has now.
            let list = source.read().await.map_err(|e| explain(&e));
            *state.lock().unwrap() = State {
                list: Some(list),
                busy: false,
                outcome: Some(outcome),
                unseen: true,
            };
            repaint();
        });
    }
}

/// The form's two password fields.
pub fn password_ids() -> [egui::Id; 2] {
    ["user-password", "user-password-again"].map(egui::Id::unique)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn settled(u: &Users) -> State {
        for _ in 0..400 {
            let s = u.get("nvr/").expect("open");
            if s.list.is_some() && !s.busy {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("no answer");
    }

    async fn opened(viewer: bool, refuses: bool) -> Users {
        let mut u = Users::default();
        assert!(u.get("nvr/").is_none());
        let source = Source::Sample(Sample::new(viewer, refuses));
        u.open(&rt(), &repaint(), "nvr/", source);
        settled(&u).await;
        u
    }

    fn rt() -> tokio::runtime::Handle {
        tokio::runtime::Handle::current()
    }

    fn repaint() -> Repaint {
        Arc::new(|| {})
    }

    fn people(s: &State) -> Vec<(String, u8, bool)> {
        let list = s.list.as_ref().unwrap().as_ref().unwrap();
        let all = list.people.iter();
        all.map(|p| (p.name.clone(), p.level, p.own)).collect()
    }

    fn person(name: &str, level: u8) -> (String, u8, bool) {
        (name.into(), level, name == SAMPLE_USER)
    }

    fn filled(task: Task, name: &str, password: &str) -> Form {
        Form {
            name: name.into(),
            password: password.into(),
            again: password.into(),
            ..Form::new("nvr/", task)
        }
    }

    #[tokio::test]
    async fn users_are_added_changed_and_deleted() {
        let ctx = egui::Context::default();
        let mut u = opened(false, false).await;
        let start = [person("admin", 1), person("anna", 1), person("guest", 0)];
        assert_eq!(people(&settled(&u).await), start);

        u.form = Some(filled(Task::Add, " tom ", "pw"));
        u.send_form(&ctx, &rt(), &repaint());
        assert!(u.form.is_none(), "the passwords are gone");
        let s = settled(&u).await;
        assert_eq!(s.outcome, Some(Ok("tom was added.".into())));
        let mut now = start.to_vec();
        now.push(person("tom", 0));
        assert_eq!(people(&s), now);

        u.form = Some(filled(Task::Password("tom".into()), "", "other"));
        u.send_form(&ctx, &rt(), &repaint());
        let s = settled(&u).await;
        assert_eq!(s.outcome, Some(Ok("tom has a new password.".into())));
        assert_eq!(people(&s), now);

        u.change(&rt(), &repaint(), "nvr/", UserChange::delete("tom"));
        let s = settled(&u).await;
        assert_eq!(s.outcome, Some(Ok("tom was deleted.".into())));
        assert_eq!(people(&s), start);
    }

    #[tokio::test]
    async fn a_refused_change_shows_what_the_device_has() {
        let mut u = opened(false, true).await;
        let before = people(&settled(&u).await);
        u.change(&rt(), &repaint(), "nvr/", UserChange::delete("guest"));
        let s = settled(&u).await;
        assert_eq!(
            s.outcome,
            Some(Err("the device refused it (code 400)".into()))
        );
        assert_eq!(people(&s), before);
        // Another device's list isn't open: nothing to send to.
        u.change(&rt(), &repaint(), "cam/", UserChange::delete("guest"));
        assert!(u.get("cam/").is_none());
    }

    #[tokio::test]
    async fn only_an_administrator_may_change_them() {
        let list = |s: State| s.list.unwrap().unwrap();
        let mut u = opened(true, false).await;
        assert!(!list(settled(&u).await).may_change);
        u.change(&rt(), &repaint(), "nvr/", UserChange::delete("guest"));
        let s = settled(&u).await;
        assert!(matches!(&s.outcome, Some(Err(e)) if e.contains("not an administrator")));
        assert_eq!(people(&s).len(), 3);
        // The ability info says so, or the device doesn't list who is signed in.
        let users = Sample::new(false, false).users.lock().unwrap().clone();
        assert!(List::new(&users, "admin", false).may_change);
        assert!(!List::new(&users, "admin", true).may_change);
        assert!(!List::new(&users, "nobody", false).may_change);
    }

    #[test]
    fn a_form_is_sent_only_when_it_is_complete() {
        let problem = |f: &Form| f.problem();
        let waits = Some(String::new());
        let ok = filled(Task::Add, "tom", "aZ9@$*~_-+=!?.,:;'()[]");
        assert_eq!(problem(&ok), None);
        assert_eq!(problem(&filled(Task::Add, " ", "pw")), waits);
        assert_eq!(problem(&filled(Task::Add, "tom", "")), waits);
        assert_eq!(
            problem(&filled(Task::Password("tom".into()), "", "pw")),
            None
        );
        // While the second one is being typed it isn't wrong yet.
        let mut f = filled(Task::Add, "tom", "password");
        f.again = "pass".into();
        assert_eq!(problem(&f), waits);
        f.again = "pasta".into();
        assert!(problem(&f).unwrap().contains("not the same"));
        let long = |n: usize| problem(&filled(Task::Add, "tom", &"a".repeat(n)));
        assert_eq!(long(31), None);
        assert!(long(32).unwrap().contains("31"));
        for odd in ["a b", "a#", "a&", "é", "a\"", "a%"] {
            assert!(
                problem(&filled(Task::Add, "tom", odd)).is_some_and(|p| p.contains("letters")),
                "{odd}"
            );
        }
    }

    #[tokio::test]
    async fn the_outcome_of_a_change_waits_for_the_page() {
        let ctx = egui::Context::default();
        let mut u = opened(false, true).await;
        u.change(&rt(), &repaint(), "nvr/", UserChange::delete("guest"));
        // Under way: the list can't be closed, or read again under it.
        u.close(&ctx, "nvr/");
        u.open(
            &rt(),
            &repaint(),
            "nvr/",
            Source::Sample(Sample::new(true, false)),
        );
        u.leave(&ctx);
        assert!(u.get("nvr/").is_some_and(|s| s.busy));
        assert!(matches!(settled(&u).await.outcome, Some(Err(_))));
        u.leave(&ctx);
        assert!(!u.is_empty(), "not shown yet");
        u.seen("nvr/");
        u.leave(&ctx);
        assert!(u.is_empty());
        // Signed out: nobody to tell.
        let mut u = opened(false, true).await;
        u.change(&rt(), &repaint(), "nvr/", UserChange::delete("guest"));
        u.retain(&ctx, |_| false);
        assert!(u.is_empty());
    }

    #[test]
    fn leaving_the_page_drops_the_passwords() {
        let ctx = egui::Context::default();
        let mut u = Users {
            form: Some(filled(Task::Add, "tom", "pw")),
            ..Users::default()
        };
        let id = password_ids()[0];
        egui::text_edit::TextEditState::default().store(&ctx, id);
        u.retain(&ctx, |p| p == "nvr/");
        assert!(u.form.is_some());
        u.leave(&ctx);
        assert!(u.form.is_none());
        assert!(egui::text_edit::TextEditState::load(&ctx, id).is_none());
    }
}
