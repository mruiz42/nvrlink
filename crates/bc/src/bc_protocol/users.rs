//! The users of a device. nvrlink patch: every change goes through [`UserChange`]. Upstream
//! echoed the state the device gave for the other users, asked as "admin" whoever was signed
//! in, and took the answer's word for it.

use std::time::Duration;

use super::{settings::READ_BACK, BcCamera, Error, ReadKind, Result};
use crate::bc::{model::*, xml::*};
use zeroize::Zeroizing;

/// How long the list, and the answer to a change, may take.
const REPLY_TIMEOUT: Duration = Duration::from_secs(8);
const SET_TIMEOUT: Duration = Duration::from_secs(3);

/// `user_level` of a user who may only look, and of an administrator.
pub const LEVEL_USER: u8 = 0;
/// See [`LEVEL_USER`].
pub const LEVEL_ADMIN: u8 = 1;

/// One change to one user. There is none for the level: as far as neolink could see, a device
/// changes only the password of a user it has.
#[derive(Clone)]
pub enum UserChange {
	/// Add a user
	Add {
		/// The new name
		name: String,
		/// Wiped when dropped
		password: Zeroizing<String>,
		/// [`LEVEL_USER`] or [`LEVEL_ADMIN`]
		level: u8,
	},
	/// Give a user another password
	Password {
		/// Whose
		name: String,
		/// Wiped when dropped
		password: Zeroizing<String>,
	},
	/// Delete a user
	Delete {
		/// Whom
		name: String,
	},
}

/// Without the passwords.
impl std::fmt::Debug for UserChange {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let what = match self {
			UserChange::Add { .. } => "Add",
			UserChange::Password { .. } => "Password",
			UserChange::Delete { .. } => "Delete",
		};
		f.debug_tuple(what).field(&self.name()).finish()
	}
}

impl UserChange {
	/// Add `name` with `level`.
	pub fn add(name: impl Into<String>, password: String, level: u8) -> Self {
		UserChange::Add {
			name: name.into(),
			password: Zeroizing::new(password),
			level,
		}
	}

	/// Give `name` another password.
	pub fn password(name: impl Into<String>, password: String) -> Self {
		UserChange::Password {
			name: name.into(),
			password: Zeroizing::new(password),
		}
	}

	/// Delete `name`.
	pub fn delete(name: impl Into<String>) -> Self {
		UserChange::Delete { name: name.into() }
	}

	/// The user it is about.
	pub fn name(&self) -> &str {
		match self {
			UserChange::Add { name, .. }
			| UserChange::Password { name, .. }
			| UserChange::Delete { name } => name,
		}
	}

	/// The list to send to a device that has `users`, for a change made by `own`: everyone
	/// else is marked as not to be touched, whatever state the device gave.
	///
	/// `own` has to be an administrator and can't be the one changed, so there is always an
	/// administrator left.
	pub fn apply(&self, users: &[User], own: &str) -> Result<Vec<User>> {
		if !own_entry(users, own).is_some_and(|u| u.user_level == LEVEL_ADMIN) {
			return Err(Error::Users(
				"the user you are signed in as is not an administrator",
			));
		}
		if same_name(self.name(), own) {
			return Err(Error::Users("this is the user you are signed in as"));
		}
		let mut list: Vec<User> = users
			.iter()
			.map(|u| User {
				user_set_state: "none".to_owned(),
				password: None,
				..u.clone()
			})
			.collect();
		let mut named = list.iter_mut().filter(|u| u.user_name == self.name());
		let (found, twice) = (named.next(), named.next().is_some());
		if twice {
			return Err(Error::Users("the device has two users with this name"));
		}
		match (self, found) {
			(UserChange::Add { .. }, Some(u)) => {
				return Err(Error::UserAlreadyExists {
					user_name: u.user_name.clone(),
				})
			}
			(
				UserChange::Add {
					name,
					password,
					level,
				},
				None,
			) => list.push(User {
				user_set_state: "add".to_owned(),
				user_name: name.clone(),
				password: Some(password.to_string()),
				user_level: *level,
				user_id: None,
				login_state: None,
			}),
			(UserChange::Password { password, .. }, Some(u)) => {
				u.user_set_state = "modify".to_owned();
				u.password = Some(password.to_string());
			}
			(UserChange::Delete { .. }, Some(u)) => u.user_set_state = "delete".to_owned(),
			(_, None) => {
				return Err(Error::UserNotFound {
					user_name: self.name().to_owned(),
				})
			}
		}
		Ok(list)
	}

	/// What is wrong with `after`, the device's list once it had `before` and was sent this.
	fn check(&self, before: &[User], after: &[User]) -> Result<()> {
		let level = |list: &[User]| {
			list.iter()
				.find(|u| u.user_name == self.name())
				.map(|u| u.user_level)
		};
		let (ok, why) = match self {
			UserChange::Add { level: l, .. } => (
				level(after) == Some(*l),
				"the device did not add the user as asked",
			),
			UserChange::Password { .. } => (
				level(after).is_some() && level(after) == level(before),
				"the device changed more than the password",
			),
			UserChange::Delete { .. } => {
				(level(after).is_none(), "the device still has the user")
			}
		};
		if !ok {
			return Err(Error::Users(why));
		}
		let others = |list: &[User]| {
			let mut all: Vec<(String, u8)> = list
				.iter()
				.filter(|u| u.user_name != self.name())
				.map(|u| (u.user_name.clone(), u.user_level))
				.collect();
			all.sort();
			all
		};
		if others(before) != others(after) {
			return Err(Error::Users(
				"the device's other users are not the same as before: check the list",
			));
		}
		Ok(())
	}
}

fn same_name(a: &str, b: &str) -> bool {
	a.to_lowercase() == b.to_lowercase()
}

/// The entry of the signed-in user `own`.
pub fn own_entry<'a>(users: &'a [User], own: &str) -> Option<&'a User> {
	let exact = users.iter().find(|u| u.user_name == own);
	exact.or_else(|| users.iter().find(|u| same_name(&u.user_name, own)))
}

impl BcCamera {
	/// The ability info says that this login may look at the users but not change them.
	pub async fn users_read_only(&self) -> bool {
		matches!(self.has_ability("user").await, ReadKind::ReadOnly)
	}

	/// Returns all users configured in the camera, without the passwords that some send
	/// along. A device that doesn't list the ability decides by itself.
	pub async fn get_users(&self) -> Result<UserList> {
		let connection = self.get_connection();

		let msg_num = self.new_message_num();
		let mut sub_get = connection
			.subscribe(MSG_ID_GET_ABILITY_SUPPORT, msg_num)
			.await?;
		let get = Bc {
			meta: BcMeta {
				msg_id: MSG_ID_GET_ABILITY_SUPPORT,
				channel_id: self.channel_id,
				msg_num,
				response_code: 0,
				stream_type: 0,
				class: 0x6414,
			},
			body: BcBody::ModernMsg(ModernMsg {
				extension: Some(Extension {
					user_name: Some(self.get_credentials().username.clone()),
					..Default::default()
				}),
				payload: None,
			}),
		};

		sub_get.send(get).await?;
		let msg = tokio::time::timeout(REPLY_TIMEOUT, sub_get.recv()).await??;
		if msg.meta.response_code != 200 {
			return Err(Error::CameraServiceUnavailable {
				id: msg.meta.msg_id,
				code: msg.meta.response_code,
			});
		}

		// Valid message with response_code == 200
		if let BcBody::ModernMsg(ModernMsg {
			payload: Some(BcPayloads::BcXml(BcXml {
				user_list: Some(user_list),
				..
			})),
			..
		}) = msg.body
		{
			Ok(user_list)
		} else {
			Err(Error::UnintelligibleReply {
				reply: std::sync::Arc::new(msg),
				why: "Expected ModernMsg payload with a user_list but it was not received",
			})
		}
	}

	/// Make `change` and return the users the device has afterwards. An error after the list
	/// was sent doesn't mean that nothing changed: read it again.
	pub async fn change_user(&self, change: &UserChange) -> Result<Vec<User>> {
		if self.users_read_only().await {
			return Err(Error::Users(
				"the user you are signed in as may not change the users",
			));
		}
		let before = self.get_users().await?.user_list.unwrap_or_default();
		let list = change.apply(&before, &self.get_credentials().username)?;
		let answered = self.set_users(list).await?;
		let mut result = Err(Error::Other("the change was not checked"));
		for wait in READ_BACK {
			tokio::time::sleep(wait).await;
			// It may be busy for a moment.
			result = self.get_users().await.and_then(|list| {
				let after = list.user_list.unwrap_or_default();
				change.check(&before, &after).map(|()| after)
			});
			if result.is_ok() {
				break;
			}
		}
		// The list doesn't show whether a password was taken: only the answer does.
		if !answered && result.is_ok() && matches!(change, UserChange::Password { .. }) {
			return Err(Error::Users(
				"the device didn't answer; it may have the new password all the same",
			));
		}
		result
	}

	/// Add a new user. See [`Self::change_user`].
	pub async fn add_user(
		&self,
		user_name: String,
		password: String,
		user_level: u8,
	) -> Result<()> {
		let change = UserChange::add(user_name, password, user_level);
		self.change_user(&change).await.map(|_| ())
	}

	/// Change a user's password. See [`Self::change_user`].
	pub async fn modify_user(&self, user_name: String, password: String) -> Result<()> {
		let change = UserChange::password(user_name, password);
		self.change_user(&change).await.map(|_| ())
	}

	/// Remove a user. See [`Self::change_user`].
	pub async fn delete_user(&self, user_name: String) -> Result<()> {
		let change = UserChange::delete(user_name);
		self.change_user(&change).await.map(|_| ())
	}

	/// Send the whole list. False when the device didn't answer: some say nothing on success.
	async fn set_users(&self, users: Vec<User>) -> Result<bool> {
		let bcxml = BcXml {
			user_list: Some(UserList {
				version: "1.1".to_owned(),
				user_list: Some(users),
			}),
			..Default::default()
		};

		let connection = self.get_connection();
		let msg_num = self.new_message_num();
		let mut sub_set = connection
			.subscribe(MSG_ID_UPDATE_USER_LIST, msg_num)
			.await?;

		let set = Bc {
			meta: BcMeta {
				msg_id: MSG_ID_UPDATE_USER_LIST,
				channel_id: self.channel_id,
				msg_num,
				response_code: 0,
				stream_type: 0,
				class: 0x6414,
			},
			body: BcBody::ModernMsg(ModernMsg {
				extension: None,
				payload: Some(BcPayloads::BcXml(bcxml)),
			}),
		};

		sub_set.send(set).await?;
		let Ok(reply) = tokio::time::timeout(SET_TIMEOUT, sub_set.recv()).await else {
			return Ok(false);
		};
		let meta = reply?.meta;
		if meta.response_code != 200 {
			return Err(Error::CameraServiceUnavailable {
				id: meta.msg_id,
				code: meta.response_code,
			});
		}
		Ok(true)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::bc_protocol::connection::mock::{
		reply_200_empty, reply_200_xml, reply_err_code, MockConnection, MockConnectionBuilder,
	};

	const PASSWORD: &str = "not-a-real-one";

	fn user(name: &str, level: u8, state: &str) -> User {
		User {
			user_set_state: state.to_owned(),
			user_name: name.to_owned(),
			password: None,
			user_level: level,
			user_id: Some(0),
			login_state: Some(u8::from(name == "admin")),
		}
	}

	/// An odd state on one of them: it must not be sent back.
	fn three() -> Vec<User> {
		vec![
			user("admin", 1, "none"),
			user("anna", 1, "modify"),
			user("guest", 0, "none"),
		]
	}

	fn without(name: &str) -> Vec<User> {
		three().into_iter().filter(|u| u.user_name != name).collect()
	}

	fn with(name: &str, level: u8) -> Vec<User> {
		let mut list = three();
		list.push(user(name, level, "none"));
		list
	}

	fn lists(mock: MockConnectionBuilder, users: Vec<User>) -> MockConnectionBuilder {
		mock.expect_msg(MSG_ID_GET_ABILITY_SUPPORT)
			.reply_with(move |req| {
				let BcBody::ModernMsg(m) = &req.body else {
					panic!("a modern message")
				};
				let ext = m.extension.as_ref().expect("names the user");
				assert_eq!(ext.user_name.as_deref(), Some("admin"));
				reply_200_xml(
					req,
					BcXml {
						user_list: Some(UserList {
							version: "1.1".to_owned(),
							user_list: Some(users),
						}),
						..Default::default()
					},
				)
			})
	}

	/// The list is sent, and is exactly this text.
	fn takes(mock: MockConnectionBuilder, users: &str) -> MockConnectionBuilder {
		let expected = format!(
			"<?xml version=\"1.0\" encoding=\"UTF-8\"?><body><UserList version=\"1.1\">\
			{users}</UserList></body>"
		);
		mock.expect_msg(MSG_ID_UPDATE_USER_LIST)
			.reply_with_xml(move |req, xml| {
				let sent = String::from_utf8(xml.serialize(Vec::new()).unwrap()).unwrap();
				assert_eq!(sent, expected);
				reply_200_empty(req)
			})
	}

	async fn change(mock: MockConnectionBuilder, change: UserChange) -> Result<Vec<User>> {
		let cam = BcCamera::from_mock_connection(mock.build().await).await;
		cam.change_user(&change).await
	}

	/// An entry as it has to be sent.
	fn entry(name: &str, password: &str, id: &str, level: u8, login: &str, state: &str) -> String {
		format!(
			"<User><userName>{name}</userName>{password}{id}<userLevel>{level}</userLevel>\
			{login}<userSetState>{state}</userSetState></User>"
		)
	}

	fn kept(name: &str, level: u8, state: &str) -> String {
		let login = format!("<loginState>{}</loginState>", u8::from(name == "admin"));
		entry(name, "", "<userId>0</userId>", level, &login, state)
	}

	#[tokio::test]
	async fn adding_sends_the_new_user_and_leaves_the_others() {
		let new = entry("tom &amp; co", "<password>p&lt;w</password>", "", 0, "", "add");
		let sent = kept("admin", 1, "none") + &kept("anna", 1, "none") + &kept("guest", 0, "none");
		let mock = takes(lists(MockConnection::new(), three()), &(sent + &new));
		let mock = lists(mock, with("tom & co", 0));
		let got = change(mock, UserChange::add("tom & co", "p<w".into(), 0)).await;
		assert_eq!(got.unwrap(), with("tom & co", 0));
	}

	#[tokio::test]
	async fn an_administrator_is_added_as_one() {
		let new = entry("tom", "<password>pw</password>", "", 1, "", "add");
		let sent = kept("admin", 1, "none") + &kept("anna", 1, "none") + &kept("guest", 0, "none");
		let mock = takes(lists(MockConnection::new(), three()), &(sent + &new));
		let mock = lists(mock, with("tom", 1));
		let got = change(mock, UserChange::add("tom", "pw".into(), LEVEL_ADMIN)).await;
		assert_eq!(got.unwrap(), with("tom", 1));
	}

	#[tokio::test]
	async fn a_password_is_sent_for_one_user_only() {
		let login = "<loginState>0</loginState>";
		let id = "<userId>0</userId>";
		let anna = entry("anna", "<password>pw</password>", id, 1, login, "modify");
		let sent = kept("admin", 1, "none") + &anna + &kept("guest", 0, "none");
		let mock = takes(lists(MockConnection::new(), three()), &sent);
		let got = change(
			lists(mock, three()),
			UserChange::password("anna", "pw".into()),
		)
		.await;
		assert_eq!(got.unwrap(), three());
	}

	#[tokio::test]
	async fn deleting_marks_one_user_only() {
		let sent =
			kept("admin", 1, "none") + &kept("anna", 1, "none") + &kept("guest", 0, "delete");
		let mock = takes(lists(MockConnection::new(), three()), &sent);
		let got = change(lists(mock, without("guest")), UserChange::delete("guest")).await;
		assert_eq!(got.unwrap(), without("guest"));
	}

	#[tokio::test]
	async fn nothing_is_sent_for_a_change_that_is_not_allowed() {
		// The scripts have no write: one would fail the test.
		let change = |users: Vec<User>, c: UserChange| {
			change(lists(MockConnection::new(), users), c)
		};
		// The signed-in user, in any spelling. As only an administrator gets this far, the
		// last one is always the signed-in one.
		for name in ["admin", "Admin"] {
			for c in [
				UserChange::delete(name),
				UserChange::password(name, PASSWORD.into()),
			] {
				let e = change(three(), c).await.unwrap_err();
				assert!(matches!(e, Error::Users(why) if why.contains("signed in as")));
			}
		}
		let e = change(three(), UserChange::add("anna", PASSWORD.into(), 0)).await;
		assert!(matches!(e, Err(Error::UserAlreadyExists { user_name }) if user_name == "anna"));
		for c in [
			UserChange::delete("nobody"),
			UserChange::password("nobody", PASSWORD.into()),
		] {
			let e = change(three(), c).await;
			assert!(matches!(e, Err(Error::UserNotFound { user_name }) if user_name == "nobody"));
		}
		// Which of the two would it be?
		let e = change(with("guest", 1), UserChange::delete("guest")).await;
		assert!(matches!(e, Err(Error::Users(why)) if why.contains("two users")));
		// Signed in as someone who is no administrator, or isn't listed.
		for users in [
			vec![user("admin", 0, "none"), user("anna", 1, "none")],
			without("admin"),
			Vec::new(),
		] {
			let e = change(users, UserChange::delete("anna")).await;
			assert!(matches!(e, Err(Error::Users(why)) if why.contains("not an administrator")));
		}
	}

	#[tokio::test]
	async fn a_login_that_may_only_look_sends_nothing() {
		let cam = BcCamera::from_mock_connection(MockConnection::new().build().await).await;
		cam.test_set_ability("user", false).await;
		assert!(cam.users_read_only().await);
		let e = cam.delete_user("guest".into()).await;
		assert!(matches!(e, Err(Error::Users(_))));
	}

	#[tokio::test]
	async fn a_refusal_is_reported() {
		let mock = lists(MockConnection::new(), three())
			.expect_msg(MSG_ID_UPDATE_USER_LIST)
			.reply_with(|req| reply_err_code(req, 400));
		let e = change(mock, UserChange::delete("guest")).await;
		assert!(matches!(
			e,
			Err(Error::CameraServiceUnavailable { id: 59, code: 400 })
		));
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_GET_ABILITY_SUPPORT)
			.reply_with(|req| reply_err_code(req, 400));
		let e = change(mock, UserChange::delete("guest")).await;
		assert!(matches!(
			e,
			Err(Error::CameraServiceUnavailable { id: 58, code: 400 })
		));
	}

	#[tokio::test(start_paused = true)]
	async fn a_device_that_answers_nothing_is_judged_by_its_list() {
		let silent = || {
			lists(MockConnection::new(), three())
				.expect_msg(MSG_ID_UPDATE_USER_LIST)
				.reply_none()
		};
		// Still the old list at first.
		let mock = lists(lists(silent(), three()), without("guest"));
		let got = change(mock, UserChange::delete("guest")).await;
		assert_eq!(got.unwrap(), without("guest"));
		// The list doesn't show a password.
		let mock = lists(silent(), three());
		let e = change(mock, UserChange::password("anna", PASSWORD.into())).await;
		assert!(matches!(e, Err(Error::Users(why)) if why.contains("didn't answer")));
	}

	#[tokio::test(start_paused = true)]
	async fn a_device_that_is_busy_after_a_change_is_asked_again() {
		let mock = lists(MockConnection::new(), three())
			.expect_msg(MSG_ID_UPDATE_USER_LIST)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_GET_ABILITY_SUPPORT)
			.reply_with(|req| reply_err_code(req, 400));
		let got = change(lists(mock, without("guest")), UserChange::delete("guest")).await;
		assert_eq!(got.unwrap().len(), 2);
	}

	#[tokio::test(start_paused = true)]
	async fn a_change_that_went_wrong_is_an_error() {
		let after = |users: fn() -> Vec<User>| {
			let mut mock = lists(MockConnection::new(), three())
				.expect_msg(MSG_ID_UPDATE_USER_LIST)
				.reply_with(reply_200_empty);
			for _ in READ_BACK {
				mock = lists(mock, users());
			}
			mock
		};
		let fails = |e: Result<Vec<User>>, with: &str| {
			assert!(matches!(e, Err(Error::Users(why)) if why.contains(with)), "{with}");
		};
		let delete = || UserChange::delete("guest");
		fails(change(after(three), delete()).await, "still has");
		fails(
			change(after(|| vec![user("admin", 1, "none")]), delete()).await,
			"other users",
		);
		let add = || UserChange::add("tom", PASSWORD.into(), 0);
		fails(change(after(three), add()).await, "did not add");
		fails(change(after(|| with("tom", 1)), add()).await, "did not add");
	}

	#[tokio::test]
	async fn a_reply_without_users_is_an_error() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_GET_ABILITY_SUPPORT)
			.reply_with(|req| reply_200_xml(req, BcXml::default()));
		let cam = BcCamera::from_mock_connection(mock.build().await).await;
		assert!(matches!(
			cam.get_users().await,
			Err(Error::UnintelligibleReply { .. })
		));
	}

	#[test]
	fn passwords_are_not_printed_or_kept_from_the_device() {
		let c = UserChange::add("tom", PASSWORD.into(), 0);
		let sent = c.apply(&three(), "admin").unwrap();
		assert_eq!(sent[3].password.as_deref(), Some(PASSWORD));
		for text in [format!("{c:?}"), format!("{sent:?}")] {
			assert!(text.contains("tom") && !text.contains(PASSWORD), "{text}");
		}
		// Devices send everyone's password along with the list.
		let reply = format!(
			"<body><UserList version=\"1.1\"><User><userName>tom</userName>\
			<password>{PASSWORD}</password><userLevel>0</userLevel></User></UserList></body>"
		);
		let xml = BcXml::try_parse(reply.as_bytes()).unwrap();
		assert!(!format!("{xml:?}").contains(PASSWORD));
		let users = xml.user_list.unwrap().user_list.unwrap();
		assert_eq!((users.len(), &users[0].password), (1, &None));
	}
}
