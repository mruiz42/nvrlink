//! Read and change camera settings as XML text (nvrlink patch).
//!
//! Every setting is a section of XML with a message to read it and one to write it. A
//! change reads the section, replaces the values asked for and nothing else, writes it
//! back, and reads it again: some firmware answers a refused change with nothing at all,
//! or with "OK", so only what it reports afterwards says whether it was taken.

use std::time::Duration;

use super::{BcCamera, Error, Result};
use crate::bc::{model::*, xml::*, xml_edit};

/// How long a read, and the answer to a write, may take. An NVR passes both on to the
/// camera, which can be slow.
const REPLY_TIMEOUT: Duration = Duration::from_secs(8);
/// A write that isn't answered by then is judged by reading back.
const SET_TIMEOUT: Duration = Duration::from_secs(3);
/// When to look whether a change was taken. Some cameras still report the old value for a
/// moment.
pub(super) const READ_BACK: [Duration; 4] = [
	Duration::ZERO,
	Duration::from_millis(300),
	Duration::from_secs(1),
	Duration::from_secs(2),
];

/// A change to one value: its path (see [`xml_edit`]) and the new text.
pub type Edit<'a> = (&'a str, String);

impl BcCamera {
	pub(super) fn setting_message(&self, msg_id: u32, msg_num: u16, xml: Option<String>) -> Bc {
		Bc {
			meta: BcMeta {
				msg_id,
				channel_id: self.channel_id,
				msg_num,
				response_code: 0,
				stream_type: 0,
				class: 0x6414,
			},
			body: BcBody::ModernMsg(ModernMsg {
				extension: Some(Extension {
					channel_id: Some(self.channel_id),
					..Default::default()
				}),
				payload: xml.map(|text| {
					BcPayloads::BcXml(if is_private_setting(msg_id) {
						BcXml {
							private: Some(PrivateXml(text)),
							..Default::default()
						}
					} else {
						BcXml {
							raw: Some(text),
							..Default::default()
						}
					})
				}),
			}),
		}
	}

	/// The settings section that message `get_id` reads, as the camera sent it.
	pub async fn read_setting(&self, get_id: u32) -> Result<String> {
		self.read_setting_for(get_id, None).await
	}

	/// The same for a section that the request has to name in `ask`, like the object
	/// detection of one type.
	pub async fn read_setting_for(&self, get_id: u32, ask: Option<&str>) -> Result<String> {
		let msg_num = self.new_message_num();
		let ask = self.setting_message(get_id, msg_num, ask.map(str::to_owned));
		self.read_reply(ask).await
	}

	/// The same for a section about the device as a whole, like its disks: the request names
	/// no channel. Firmware that wants one anyway is asked again with it.
	pub async fn read_device_setting(&self, get_id: u32) -> Result<String> {
		let mut ask = self.setting_message(get_id, self.new_message_num(), None);
		ask.body = BcBody::ModernMsg(ModernMsg::default());
		match self.read_reply(ask).await {
			Err(Error::CameraServiceUnavailable { .. }) => self.read_setting(get_id).await,
			reply => reply,
		}
	}

	/// Write a section about the device as a whole, without a channel. Nothing is read back:
	/// a clock runs on, so its caller has to judge what it then shows.
	pub async fn write_device_setting(&self, set_id: u32, xml: String) -> Result<()> {
		let mut set = self.setting_message(set_id, self.new_message_num(), Some(xml));
		if let BcBody::ModernMsg(m) = &mut set.body {
			m.extension = None;
		}
		self.send_write(set).await
	}

	async fn read_reply(&self, ask: Bc) -> Result<String> {
		let get_id = ask.meta.msg_id;
		let connection = self.get_connection();
		let mut sub = connection.subscribe(get_id, ask.meta.msg_num).await?;
		sub.send(ask).await?;
		let reply = tokio::time::timeout(REPLY_TIMEOUT, sub.recv()).await??;
		if reply.meta.response_code != 200 {
			return Err(Error::CameraServiceUnavailable {
				id: get_id,
				code: reply.meta.response_code,
			});
		}
		match reply.body {
			BcBody::ModernMsg(ModernMsg {
				payload: Some(BcPayloads::BcXml(BcXml { raw: Some(raw), .. })),
				..
			}) => Ok(raw),
			BcBody::ModernMsg(ModernMsg {
				payload:
					Some(BcPayloads::BcXml(BcXml {
						private: Some(PrivateXml(text)),
						..
					})),
				..
			}) => Ok(text),
			_ => Err(Error::Other("the camera sent no settings")),
		}
	}

	/// Change values in the section read with `get_id` and written with `set_id`. Returns
	/// the section as the camera reports it afterwards, which has the new values: if it
	/// doesn't, this fails with [`Error::SettingNotApplied`].
	pub async fn change_setting(
		&self,
		get_id: u32,
		set_id: u32,
		edits: &[Edit<'_>],
	) -> Result<String> {
		self.change_setting_for(get_id, None, set_id, edits).await
	}

	/// The same for a section that reading has to name (see [`Self::read_setting_for`]).
	pub async fn change_setting_for(
		&self,
		get_id: u32,
		ask: Option<&str>,
		set_id: u32,
		edits: &[Edit<'_>],
	) -> Result<String> {
		let old = self.read_setting_for(get_id, ask).await?;
		let mut new = old.clone();
		for (path, value) in edits {
			new = xml_edit::set(&new, path, value)?;
		}
		if new == old {
			return Ok(old);
		}
		self.write_setting(set_id, new).await?;
		self.read_back(get_id, ask, edits).await
	}

	/// The section once it has `edits`, or why it doesn't get them.
	pub(super) async fn read_back(
		&self,
		get_id: u32,
		ask: Option<&str>,
		edits: &[Edit<'_>],
	) -> Result<String> {
		let mut result = Err(Error::Other("the change was not checked"));
		for wait in READ_BACK {
			tokio::time::sleep(wait).await;
			// A camera that switches its stream may refuse to answer for a moment.
			result = match self.read_setting_for(get_id, ask).await {
				Ok(now) => match not_applied(&now, edits) {
					None => return Ok(now),
					Some(e) => Err(e),
				},
				Err(e) => Err(e),
			};
		}
		result
	}

	/// Send a whole section. No answer is not an error here: see [`SET_TIMEOUT`].
	pub(super) async fn write_setting(&self, set_id: u32, xml: String) -> Result<()> {
		let set = self.setting_message(set_id, self.new_message_num(), Some(xml));
		self.send_write(set).await
	}

	async fn send_write(&self, set: Bc) -> Result<()> {
		let connection = self.get_connection();
		let mut sub = connection
			.subscribe(set.meta.msg_id, set.meta.msg_num)
			.await?;
		sub.send(set).await?;
		super::set_helpers::await_set_reply_with_quirk(&mut sub, SET_TIMEOUT).await
	}
}

/// The first of `edits` that `now` doesn't have.
fn not_applied(now: &str, edits: &[Edit<'_>]) -> Option<Error> {
	edits.iter().find_map(|(path, wanted)| {
		let got = xml_edit::get(now, path);
		(got.as_deref() != Some(wanted.trim())).then(|| Error::SettingNotApplied {
			path: (*path).to_owned(),
			wanted: wanted.clone(),
			got: got.unwrap_or_else(|| "missing".to_owned()),
		})
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::bc_protocol::connection::mock::{
		reply_200_empty, reply_200_xml, reply_err_code, MockConnection, MockConnectionBuilder,
	};

	const LED: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<body>\n\
		<LedState version=\"1.1\">\n<channelId>0</channelId>\n<state>auto</state>\n\
		<IRLedBrightness>77</IRLedBrightness>\n</LedState>\n</body>\n";

	fn raw(xml: String) -> BcXml {
		BcXml {
			raw: Some(xml),
			..Default::default()
		}
	}

	fn reads(mock: MockConnectionBuilder, xml: String) -> MockConnectionBuilder {
		mock.expect_msg(MSG_ID_GET_LED_STATUS)
			.reply_with(move |req| reply_200_xml(req, raw(xml)))
	}

	fn off() -> String {
		LED.replace(">auto<", ">close<")
	}

	async fn turn_off(mock: MockConnectionBuilder) -> Result<String> {
		let cam = BcCamera::from_mock_connection(mock.build().await).await;
		cam.change_setting(
			MSG_ID_GET_LED_STATUS,
			MSG_ID_SET_LED_STATUS,
			&[("LedState/state", "close".into())],
		)
		.await
	}

	#[tokio::test]
	async fn a_change_sends_everything_else_back_as_it_came() {
		let mock = reads(MockConnection::new(), LED.into())
			.expect_msg(MSG_ID_SET_LED_STATUS)
			.reply_with_xml(|req, xml| {
				// `IRLedBrightness` is not in the typed struct.
				assert_eq!(xml.raw.as_deref(), Some(off().as_str()));
				reply_200_empty(req)
			});
		assert_eq!(turn_off(reads(mock, off())).await.unwrap(), off());
	}

	#[tokio::test(start_paused = true)]
	async fn a_camera_that_answers_nothing_is_judged_by_its_value() {
		let mock = reads(MockConnection::new(), LED.into())
			.expect_msg(MSG_ID_SET_LED_STATUS)
			.reply_none();
		// Still the old value at first.
		let mock = reads(reads(mock, LED.into()), off());
		assert_eq!(turn_off(mock).await.unwrap(), off());
	}

	#[tokio::test(start_paused = true)]
	async fn a_change_the_camera_ignores_is_an_error() {
		let mut mock = reads(MockConnection::new(), LED.into())
			.expect_msg(MSG_ID_SET_LED_STATUS)
			.reply_with(reply_200_empty);
		for _ in READ_BACK {
			mock = reads(mock, LED.into());
		}
		let e = turn_off(mock).await.unwrap_err();
		assert!(
			matches!(&e, Error::SettingNotApplied { got, .. } if got == "auto"),
			"{e}"
		);
	}

	#[tokio::test(start_paused = true)]
	async fn a_camera_that_refuses_to_answer_after_a_change_is_asked_again() {
		let mock = reads(MockConnection::new(), LED.into())
			.expect_msg(MSG_ID_SET_LED_STATUS)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_GET_LED_STATUS)
			.reply_with(|req| reply_err_code(req, 400));
		assert_eq!(turn_off(reads(mock, off())).await.unwrap(), off());
	}

	#[tokio::test]
	async fn a_section_can_be_named_in_the_request() {
		let ask = "<body>\n<AiDetectCfg version=\"1.1\">\n<chn>0</chn>\n<type>people</type>\n\
			</AiDetectCfg>\n</body>";
		let people = ask.replace("</type>", "</type>\n<sensitivity>60</sensitivity>");
		let reply = people.clone();
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_GET_AI_ALARM)
			.reply_with_xml(move |req, xml| {
				assert_eq!(xml.raw.as_deref(), Some(ask));
				reply_200_xml(req, raw(reply))
			});
		let cam = BcCamera::from_mock_connection(mock.build().await).await;
		let got = cam.read_setting_for(MSG_ID_GET_AI_ALARM, Some(ask)).await;
		assert_eq!(got.unwrap(), people);
	}

	#[tokio::test]
	async fn a_device_section_is_asked_for_without_a_channel_first() {
		fn channel(req: &Bc) -> Option<u8> {
			match &req.body {
				BcBody::ModernMsg(m) => m.extension.as_ref().and_then(|e| e.channel_id),
				_ => panic!("a modern message"),
			}
		}
		let disks = "<body>\n<HddInfoList version=\"1.1\" />\n</body>";
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_GET_DISKS)
			.reply_with(|req| {
				assert_eq!(channel(req), None);
				reply_err_code(req, 400)
			})
			.expect_msg(MSG_ID_GET_DISKS)
			.reply_with(move |req| {
				assert_eq!(channel(req), Some(0));
				reply_200_xml(req, raw(disks.into()))
			});
		let cam = BcCamera::from_mock_connection(mock.build().await).await;
		let got = cam.read_device_setting(MSG_ID_GET_DISKS).await;
		assert_eq!(got.unwrap(), disks);
	}

	#[tokio::test]
	async fn a_device_section_is_written_without_a_channel() {
		let clock = "<body>\n<SystemGeneral version=\"1.1\" />\n</body>";
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SET_GENERAL)
			.reply_with_xml(move |req, xml| {
				let BcBody::ModernMsg(m) = &req.body else {
					panic!("a modern message")
				};
				assert!(m.extension.is_none());
				assert_eq!(xml.raw.as_deref(), Some(clock));
				reply_200_empty(req)
			})
			.expect_msg(MSG_ID_SET_GENERAL)
			.reply_with(|req| reply_err_code(req, 400));
		let cam = BcCamera::from_mock_connection(mock.build().await).await;
		let write = || cam.write_device_setting(MSG_ID_SET_GENERAL, clock.into());
		write().await.unwrap();
		assert!(matches!(
			write().await,
			Err(Error::CameraServiceUnavailable { code: 400, .. })
		));
	}

	#[tokio::test]
	async fn a_private_section_goes_back_whole_and_is_not_printed() {
		let ftp = |on: u8| {
			format!(
				"<body>\n<Ftp version=\"1.1\">\n<channelId>0</channelId>\n<enable>{on}</enable>\n\
				 <password>hunter2</password>\n</Ftp>\n</body>"
			)
		};
		let private = |xml: String| BcXml {
			private: Some(PrivateXml(xml)),
			..Default::default()
		};
		let (before, after) = (private(ftp(0)), private(ftp(1)));
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_GET_FTP_TASK)
			.reply_with(move |req| reply_200_xml(req, before))
			.expect_msg(MSG_ID_SET_FTP_TASK)
			.reply_with_xml(move |req, xml| {
				assert_eq!(xml.private, Some(PrivateXml(ftp(1))));
				assert!(!format!("{req:?}").contains("hunter2"));
				reply_200_empty(req)
			})
			.expect_msg(MSG_ID_GET_FTP_TASK)
			.reply_with(move |req| reply_200_xml(req, after));
		let cam = BcCamera::from_mock_connection(mock.build().await).await;
		let edits = [("Ftp/enable", "1".to_owned())];
		let got = cam.change_setting(MSG_ID_GET_FTP_TASK, MSG_ID_SET_FTP_TASK, &edits);
		assert_eq!(got.await.unwrap(), ftp(1));
	}

	#[tokio::test]
	async fn a_refusal_is_reported() {
		let mock = reads(MockConnection::new(), LED.into())
			.expect_msg(MSG_ID_SET_LED_STATUS)
			.reply_with(|req| reply_err_code(req, 400));
		assert!(matches!(
			turn_off(mock).await,
			Err(Error::CameraServiceUnavailable { code: 400, .. })
		));
	}

	#[tokio::test]
	async fn nothing_is_sent_for_a_value_that_is_missing_or_already_set() {
		// The script has no write: one would fail the test.
		let mock = reads(MockConnection::new(), off());
		assert_eq!(turn_off(mock).await.unwrap(), off());
		let mock = reads(MockConnection::new(), LED.replace("state>", "other>"));
		assert!(matches!(turn_off(mock).await, Err(Error::Setting(_))));
	}
}
