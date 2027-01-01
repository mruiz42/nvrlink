use super::{BcCamera, Error, Result};
use crate::bc::{model::*, xml::*, xml_edit};

#[cfg(test)]
use crate::bc_protocol::connection::mock::{
	reply_200_empty, reply_200_xml, reply_err_code, MockConnection, MockConnectionBuilder,
};

/// Directions used for Ptz
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
	/// To move the camera Up
	Up,
	/// To move the camera Down
	Down,
	/// To move the camera Left
	Left,
	/// To move the camera Right
	Right,
	/// To stop currently active PTZ command
	Stop,
}

/// The parts of a lens that move (nvrlink patch).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LensPart {
	/// How close the picture is.
	Zoom,
	/// The distance it is sharp at.
	Focus,
}

impl LensPart {
	fn command(self) -> &'static str {
		match self {
			LensPart::Zoom => "zoomPos",
			LensPart::Focus => "focusPos",
		}
	}
}

/// How long the answer to a command may take (nvrlink patch).
const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// What a guard point message does (nvrlink patch).
#[derive(Clone, Copy, PartialEq, Eq)]
enum GuardStep {
	/// Change whether it is on, and its time
	Set,
	/// Make the present position the guard point
	Save,
	/// Go there
	Go,
}

/// A guard point message in reolink_aio's form (nvrlink patch). The camera's own answer has
/// other elements than this, so it can't be sent back with one value changed.
fn guard_xml(channel: u8, step: GuardStep, on: bool, timeout: u32) -> String {
	let command = if step == GuardStep::Go { "toGrd" } else { "setGrd" };
	let (on, save) = (u8::from(on), u8::from(step == GuardStep::Save));
	format!(
		"<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<body>\n<PtzGuard version=\"1.1\">\n\
		 <channelId>{channel}</channelId>\n<benable>{on}</benable>\n\
		 <command>{command}</command>\n<timeout>{timeout}</timeout>\n\
		 <needSetPos>{save}</needSetPos>\n<imageName></imageName>\n</PtzGuard>\n</body>\n"
	)
}

/// Where `name` is in the camera's guard point section, and its value (nvrlink patch).
fn guard_value(xml: &str, name: &'static str) -> Result<(String, u32)> {
	let missing = || Error::from(xml_edit::EditError::Missing(name.to_owned()));
	let path = xml_edit::locate(xml, name).ok_or_else(missing)?;
	let value = xml_edit::get(xml, &path).and_then(|v| v.parse().ok());
	Ok((path, value.ok_or_else(missing)?))
}

/// What a pan/tilt camera does by itself (nvrlink patch). The messages follow reolink_aio.
impl BcCamera {
	/// Switch the guard point on or off, or change the seconds until the camera returns to
	/// it. Returns the section as the camera reports it afterwards, with the new values.
	pub async fn change_ptz_guard(&self, on: Option<bool>, timeout: Option<u32>) -> Result<String> {
		let old = self.read_setting(MSG_ID_GET_PTZ_GUARD).await?;
		let (on_path, old_on) = guard_value(&old, "benable")?;
		let (timeout_path, old_timeout) = guard_value(&old, "timeout")?;
		let on = on.unwrap_or(old_on == 1);
		let timeout = timeout.unwrap_or(old_timeout);
		if on == (old_on == 1) && timeout == old_timeout {
			return Ok(old);
		}
		let xml = guard_xml(self.channel_id, GuardStep::Set, on, timeout);
		self.write_setting(MSG_ID_SET_PTZ_GUARD, xml).await?;
		let edits = [
			(on_path.as_str(), u8::from(on).to_string()),
			(timeout_path.as_str(), timeout.to_string()),
		];
		self.read_back(MSG_ID_GET_PTZ_GUARD, None, &edits).await
	}

	/// Make the present position the guard point, in place of the old one. The camera doesn't
	/// tell where its guard point is, so only its answer says that it was saved: without one
	/// this fails.
	pub async fn save_ptz_guard(&self) -> Result<()> {
		self.guard_command(GuardStep::Save).await
	}

	/// Go to the guard point.
	pub async fn goto_ptz_guard(&self) -> Result<()> {
		self.guard_command(GuardStep::Go).await
	}

	/// The message always carries the switch and the time too: they go back as they are.
	async fn guard_command(&self, step: GuardStep) -> Result<()> {
		let now = self.read_setting(MSG_ID_GET_PTZ_GUARD).await?;
		let on = guard_value(&now, "benable")?.1 == 1;
		let timeout = guard_value(&now, "timeout")?.1;
		let xml = guard_xml(self.channel_id, step, on, timeout);
		self.command(MSG_ID_SET_PTZ_GUARD, Some(xml)).await
	}

	/// Start or stop a patrol set up in the camera, by its number.
	pub async fn run_ptz_patrol(&self, id: u32, start: bool) -> Result<()> {
		let command = if start { "StartPatrol" } else { "StopPatrol" };
		let channel = self.channel_id;
		let xml = format!(
			"<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<body>\n\
			 <PtzControl version=\"1.1\">\n<channelId>{channel}</channelId>\n\
			 <command>{command}</command>\n<patrolId>{id}</patrolId>\n</PtzControl>\n</body>\n"
		);
		self.command(MSG_ID_PTZ_CONTROL, Some(xml)).await
	}

	/// Calibrate the motors: the camera turns all the way round.
	pub async fn calibrate_ptz(&self) -> Result<()> {
		self.command(MSG_ID_PTZ_CALIBRATE, None).await
	}

	/// Send something that can't be read back. No answer is an error: it may have been done.
	async fn command(&self, msg_id: u32, xml: Option<String>) -> Result<()> {
		let connection = self.get_connection();
		let msg_num = self.new_message_num();
		let mut sub = connection.subscribe(msg_id, msg_num).await?;
		sub.send(self.setting_message(msg_id, msg_num, xml)).await?;
		let reply = tokio::time::timeout(COMMAND_TIMEOUT, sub.recv()).await??;
		if reply.meta.response_code == 200 {
			Ok(())
		} else {
			Err(Error::CameraServiceUnavailable {
				id: msg_id,
				code: reply.meta.response_code,
			})
		}
	}
}

impl BcCamera {
	/// Send a PTZ message to the camera.
	///
	/// `amount` reaches the wire as `<speed>` inside the
	/// `PtzControl` XML. Reolink firmware accepts the field as a
	/// non-negative finite number; an MQTT control payload of
	/// `NaN`, `Infinity`, or a negative value would either render
	/// as the textual literal in the XML serialiser or quietly
	/// swing the motor in the opposite direction. Validate at the
	/// boundary so the bad value never reaches the camera.
	pub async fn send_ptz(&self, direction: Direction, amount: f32) -> Result<()> {
		if !amount.is_finite() || amount < 0.0 {
			return Err(Error::Other(
				"send_ptz: amount must be a finite, non-negative f32",
			));
		}
		self.has_ability_rw("control").await?;
		let connection = self.get_connection();
		let msg_num = self.new_message_num();
		let mut sub_set = connection.subscribe(MSG_ID_PTZ_CONTROL, msg_num).await?;

		let direction_str = match direction {
			Direction::Up => "up",
			Direction::Down => "down",
			Direction::Left => "left",
			Direction::Right => "right",
			Direction::Stop => "stop",
		}
		.to_string();
		let send = Bc {
			meta: BcMeta {
				msg_id: MSG_ID_PTZ_CONTROL,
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
				payload: Some(BcPayloads::BcXml(BcXml {
					ptz_control: Some(PtzControl {
						version: xml_ver(),
						channel_id: self.channel_id,
						speed: amount,
						command: direction_str,
					}),
					..Default::default()
				})),
			}),
		};

		sub_set.send(send).await?;
		let msg = sub_set.recv().await?;

		if let BcMeta {
			response_code: 200, ..
		} = msg.meta
		{
			Ok(())
		} else {
			Err(Error::UnintelligibleReply {
				reply: std::sync::Arc::new(msg),
				why: "The camera did not accept the PtzControl xml",
			})
		}
	}

	/// Get the [PtzPreset] XML which contains the list of the preset positions known to the camera
	pub async fn get_ptz_preset(&self) -> Result<PtzPreset> {
		// Read-only operation — `get_zoom` uses the same `control`
		// ability with `_ro`. Earlier `_rw` rejected RO-only camera
		// users from listing presets.
		self.has_ability_ro("control").await?;
		let connection = self.get_connection();
		let msg_num = self.new_message_num();
		let mut sub_set = connection.subscribe(MSG_ID_GET_PTZ_PRESET, msg_num).await?;

		let send = Bc {
			meta: BcMeta {
				msg_id: MSG_ID_GET_PTZ_PRESET,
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
				payload: None,
			}),
		};

		sub_set.send(send).await?;
		let msg = sub_set.recv().await?;

		// nvrlink patch: say that it refused.
		if msg.meta.response_code != 200 {
			return Err(Error::CameraServiceUnavailable {
				id: msg.meta.msg_id,
				code: msg.meta.response_code,
			});
		}

		if let BcBody::ModernMsg(ModernMsg {
			payload: Some(BcPayloads::BcXml(BcXml {
				ptz_preset: Some(ptz_preset),
				..
			})),
			..
		}) = msg.body
		{
			Ok(ptz_preset)
		} else {
			Err(Error::UnintelligibleReply {
				reply: std::sync::Arc::new(msg),
				why: "The camera did not return a valid PtzPreset xml",
			})
		}
	}

	/// Set a PTZ preset.
	///
	/// The current position will be saved as a preset with the given [preset_id] and [name]
	pub async fn set_ptz_preset(&self, preset_id: u8, name: String) -> Result<()> {
		self.has_ability_rw("control").await?;
		let connection = self.get_connection();
		let msg_num = self.new_message_num();
		let mut sub_set = connection
			.subscribe(MSG_ID_PTZ_CONTROL_PRESET, msg_num)
			.await?;

		let preset = Preset {
			id: preset_id,
			name: Some(name),
			command: "setPos".to_owned(),
		};
		let send = Bc {
			meta: BcMeta {
				msg_id: MSG_ID_PTZ_CONTROL_PRESET,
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
				payload: Some(BcPayloads::BcXml(BcXml {
					ptz_preset: Some(PtzPreset {
						preset_list: PresetList {
							preset: vec![preset],
						},
						..Default::default()
					}),
					..Default::default()
				})),
			}),
		};

		sub_set.send(send).await?;
		let msg = sub_set.recv().await?;

		if let BcMeta {
			response_code: 200, ..
		} = msg.meta
		{
			Ok(())
		} else {
			Err(Error::UnintelligibleReply {
				reply: std::sync::Arc::new(msg),
				why: "The camera did not accept the PtzPreset xml",
			})
		}
	}

	/// The camera will attempt to move to the preset with the given ID.
	pub async fn moveto_ptz_preset(&self, preset_id: u8) -> Result<()> {
		self.has_ability_rw("control").await?;
		let connection = self.get_connection();
		let msg_num = self.new_message_num();
		let mut sub_set = connection
			.subscribe(MSG_ID_PTZ_CONTROL_PRESET, msg_num)
			.await?;

		let preset = Preset {
			id: preset_id,
			name: None,
			command: "toPos".to_owned(),
		};
		let send = Bc {
			meta: BcMeta {
				msg_id: MSG_ID_PTZ_CONTROL_PRESET,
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
				payload: Some(BcPayloads::BcXml(BcXml {
					ptz_preset: Some(PtzPreset {
						preset_list: PresetList {
							preset: vec![preset],
						},
						..Default::default()
					}),
					..Default::default()
				})),
			}),
		};

		sub_set.send(send).await?;
		let msg = sub_set.recv().await?;

		if let BcMeta {
			response_code: 200, ..
		} = msg.meta
		{
			Ok(())
		} else {
			Err(Error::UnintelligibleReply {
				reply: std::sync::Arc::new(msg),
				why: "The camera did not accept the PtzPreset xml",
			})
		}
	}

	/// The camera will zoom to a given zoom amount.
	/// Not sure what the units for this are, seems to be 1000 is 1x and 2000 is 2x
	pub async fn zoom_to(&self, zoom_pos: u32) -> Result<()> {
		let current = self.get_zoom().await?;
		let zoom_pos = zoom_pos.clamp(current.zoom.min_pos, current.zoom.max_pos);

		self.has_ability_rw("control").await?;
		self.move_lens(LensPart::Zoom, zoom_pos).await
	}

	/// Move the zoom or the focus to `pos`, which has to be in the range [`Self::get_lens`]
	/// reports (nvrlink patch: also for cameras that zoom but don't pan, so no ability is
	/// asked for).
	pub async fn move_lens(&self, part: LensPart, pos: u32) -> Result<()> {
		let connection = self.get_connection();
		let msg_num = self.new_message_num();
		let mut sub_set = connection.subscribe(MSG_ID_SET_ZOOM_FOCUS, msg_num).await?;
		let send = Bc {
			meta: BcMeta {
				msg_id: MSG_ID_SET_ZOOM_FOCUS,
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
				payload: Some(BcPayloads::BcXml(BcXml {
					start_zoom_focus: Some(StartZoomFocus {
						version: xml_ver(),
						channel_id: self.channel_id,
						command: part.command().to_string(),
						move_pos: pos,
					}),
					..Default::default()
				})),
			}),
		};

		sub_set.send(send).await?;

		let msg = sub_set.recv().await?;

		if let BcMeta {
			response_code: 200, ..
		} = msg.meta
		{
			Ok(())
		} else {
			Err(Error::UnintelligibleReply {
				reply: std::sync::Arc::new(msg),
				why: "The camera did not accept the StartZoomFocus xml",
			})
		}
	}

	/// Get the zoom xml, that has current min and max zoom values
	pub async fn get_zoom(&self) -> Result<PtzZoomFocus> {
		self.has_ability_ro("control").await?;
		self.get_lens().await
	}

	/// Where the zoom and the focus are, and how far they go (nvrlink patch: without asking
	/// for an ability, see [`Self::move_lens`]).
	pub async fn get_lens(&self) -> Result<PtzZoomFocus> {
		let connection = self.get_connection();
		let msg_num = self.new_message_num();
		let mut sub_get = connection.subscribe(MSG_ID_GET_ZOOM_FOCUS, msg_num).await?;
		let get = Bc {
			meta: BcMeta {
				msg_id: MSG_ID_GET_ZOOM_FOCUS,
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
				payload: None,
			}),
		};

		sub_get.send(get).await?;
		let msg = sub_get.recv().await?;
		if msg.meta.response_code != 200 {
			return Err(Error::CameraServiceUnavailable {
				id: msg.meta.msg_id,
				code: msg.meta.response_code,
			});
		}

		if let BcBody::ModernMsg(ModernMsg {
			payload: Some(BcPayloads::BcXml(BcXml {
				ptz_zoom_focus: Some(xml),
				..
			})),
			..
		}) = msg.body
		{
			Ok(xml)
		} else {
			Err(Error::UnintelligibleReply {
				reply: std::sync::Arc::new(msg),
				why: "Expected PtzZoomFocus xml but it was not received",
			})
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn send_ptz_happy_path() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_PTZ_CONTROL)
			.reply_with_xml(|req, xml| {
				let p = xml
					.ptz_control
					.as_ref()
					.expect("ptz_control on PTZ request");
				assert_eq!(p.command, "up");
				assert!((p.speed - 1.0).abs() < f32::EPSILON);
				assert_eq!(p.channel_id, 0);
				reply_200_empty(req)
			})
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("control", true).await;
		cam.send_ptz(Direction::Up, 1.0)
			.await
			.expect("send_ptz should succeed");
	}

	#[tokio::test]
	async fn send_ptz_missing_ability_returns_err() {
		let mock = MockConnection::new().build().await;
		let cam = BcCamera::from_mock_connection(mock).await;
		let err = cam
			.send_ptz(Direction::Up, 1.0)
			.await
			.expect_err("should fail");
		assert!(matches!(err, Error::MissingAbility { .. }));
	}

	#[tokio::test]
	async fn send_ptz_every_direction_sends_request() {
		// Pin the wire-string for every Direction. Without this, a
		// regression that mapped every direction to "up" would still
		// pass — exactly the failure mode the audit catches.
		for (d, expected_command) in [
			(Direction::Up, "up"),
			(Direction::Down, "down"),
			(Direction::Left, "left"),
			(Direction::Right, "right"),
			(Direction::Stop, "stop"),
		] {
			let mock = MockConnection::new()
				.expect_msg(MSG_ID_PTZ_CONTROL)
				.reply_with_xml(move |req, xml| {
					let p = xml.ptz_control.as_ref().expect("ptz_control");
					assert_eq!(
						p.command, expected_command,
						"Direction::{:?} must map to wire {:?}",
						d, expected_command,
					);
					assert!((p.speed - 0.5).abs() < f32::EPSILON);
					reply_200_empty(req)
				})
				.build()
				.await;
			let cam = BcCamera::from_mock_connection(mock).await;
			cam.test_set_ability("control", true).await;
			cam.send_ptz(d, 0.5).await.expect("send_ptz ok");
		}
	}

	#[tokio::test]
	async fn send_ptz_rejects_nan_inf_and_negative() {
		// Validation must reject these BEFORE any IO. Build a
		// camera with a closed mock so the `subscribe` call would
		// never succeed — if validation accidentally lets the
		// value through we'd see a different error shape.
		for amount in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.5_f32] {
			let mock = MockConnection::new().build().await;
			let cam = BcCamera::from_mock_connection(mock).await;
			cam.test_set_ability("control", true).await;
			let err = cam
				.send_ptz(Direction::Up, amount)
				.await
				.expect_err("must reject");
			assert!(
				matches!(err, Error::Other(msg) if msg.contains("send_ptz")),
				"unexpected error for amount={amount}: {err:?}"
			);
		}
	}

	#[tokio::test]
	async fn send_ptz_non_200_returns_err() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_PTZ_CONTROL)
			.reply_with(|req| reply_err_code(req, 500))
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("control", true).await;
		let err = cam
			.send_ptz(Direction::Up, 1.0)
			.await
			.expect_err("should fail");
		assert!(matches!(err, Error::UnintelligibleReply { .. }));
	}

	#[tokio::test]
	async fn get_ptz_preset_happy_path_parses_reply() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_GET_PTZ_PRESET)
			.reply_with(|req| {
				reply_200_xml(
					req,
					BcXml {
						ptz_preset: Some(PtzPreset {
							version: "1.1".to_string(),
							channel_id: 0,
							preset_list: PresetList {
								preset: vec![Preset {
									id: 1,
									name: Some("home".to_string()),
									command: "setPos".to_string(),
								}],
							},
						}),
						..Default::default()
					},
				)
			})
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("control", true).await;
		let p = cam.get_ptz_preset().await.expect("ok");
		assert_eq!(p.preset_list.preset.len(), 1);
		assert_eq!(p.preset_list.preset[0].id, 1);
	}

	#[tokio::test]
	async fn get_ptz_preset_missing_ability_returns_err() {
		let mock = MockConnection::new().build().await;
		let cam = BcCamera::from_mock_connection(mock).await;
		let err = cam.get_ptz_preset().await.expect_err("should fail");
		assert!(matches!(err, Error::MissingAbility { .. }));
	}

	#[tokio::test]
	async fn get_ptz_preset_missing_xml_returns_err() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_GET_PTZ_PRESET)
			.reply_with(|req| reply_200_xml(req, BcXml::default()))
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("control", true).await;
		let err = cam.get_ptz_preset().await.expect_err("should fail");
		assert!(matches!(err, Error::UnintelligibleReply { .. }));
	}

	#[tokio::test]
	async fn set_ptz_preset_happy_path() {
		// set_ptz_preset must wire-encode a single Preset with the
		// requested id, the requested name, and command="setPos" —
		// the field that distinguishes save from move in this RPC.
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_PTZ_CONTROL_PRESET)
			.reply_with_xml(|req, xml| {
				let p = xml.ptz_preset.as_ref().expect("ptz_preset on SET request");
				assert_eq!(p.preset_list.preset.len(), 1);
				let preset = &p.preset_list.preset[0];
				assert_eq!(preset.id, 1);
				assert_eq!(preset.name.as_deref(), Some("home"));
				assert_eq!(preset.command, "setPos");
				reply_200_empty(req)
			})
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("control", true).await;
		cam.set_ptz_preset(1, "home".to_string()).await.expect("ok");
	}

	#[tokio::test]
	async fn set_ptz_preset_missing_ability_returns_err() {
		let mock = MockConnection::new().build().await;
		let cam = BcCamera::from_mock_connection(mock).await;
		let err = cam
			.set_ptz_preset(1, "home".to_string())
			.await
			.expect_err("should fail");
		assert!(matches!(err, Error::MissingAbility { .. }));
	}

	#[tokio::test]
	async fn set_ptz_preset_non_200_returns_err() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_PTZ_CONTROL_PRESET)
			.reply_with(|req| reply_err_code(req, 500))
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("control", true).await;
		let err = cam
			.set_ptz_preset(1, "home".to_string())
			.await
			.expect_err("should fail");
		assert!(matches!(err, Error::UnintelligibleReply { .. }));
	}

	#[tokio::test]
	async fn moveto_ptz_preset_happy_path() {
		// moveto_ptz_preset shares the msg_id with set_ptz_preset; the
		// distinction is command="toPos" vs "setPos" and name=None vs
		// Some(_). Pin both so the dispatch can't accidentally save
		// over the preset when the operator asked to move to it.
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_PTZ_CONTROL_PRESET)
			.reply_with_xml(|req, xml| {
				let p = xml.ptz_preset.as_ref().expect("ptz_preset on MOVE");
				assert_eq!(p.preset_list.preset.len(), 1);
				let preset = &p.preset_list.preset[0];
				assert_eq!(preset.id, 2);
				assert_eq!(preset.name, None);
				assert_eq!(preset.command, "toPos");
				reply_200_empty(req)
			})
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("control", true).await;
		cam.moveto_ptz_preset(2).await.expect("ok");
	}

	#[tokio::test]
	async fn moveto_ptz_preset_missing_ability_returns_err() {
		let mock = MockConnection::new().build().await;
		let cam = BcCamera::from_mock_connection(mock).await;
		let err = cam.moveto_ptz_preset(1).await.expect_err("should fail");
		assert!(matches!(err, Error::MissingAbility { .. }));
	}

	#[tokio::test]
	async fn moveto_ptz_preset_non_200_returns_err() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_PTZ_CONTROL_PRESET)
			.reply_with(|req| reply_err_code(req, 500))
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("control", true).await;
		let err = cam.moveto_ptz_preset(1).await.expect_err("should fail");
		assert!(matches!(err, Error::UnintelligibleReply { .. }));
	}

	#[tokio::test]
	async fn get_zoom_happy_path() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_GET_ZOOM_FOCUS)
			.reply_with(|req| {
				reply_200_xml(
					req,
					BcXml {
						ptz_zoom_focus: Some(PtzZoomFocus {
							version: "1.1".to_string(),
							channel_id: 0,
							zoom: HelperPosition {
								cur_pos: 1500,
								min_pos: 1000,
								max_pos: 2000,
							},
							focus: HelperPosition {
								cur_pos: 0,
								min_pos: 0,
								max_pos: 0,
							},
						}),
						..Default::default()
					},
				)
			})
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("control", false).await;
		let zf = cam.get_zoom().await.expect("ok");
		assert_eq!(zf.zoom.cur_pos, 1500);
	}

	#[tokio::test]
	async fn the_focus_moves_without_a_pan_tilt_ability() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SET_ZOOM_FOCUS)
			.reply_with_xml(|req, xml| {
				let zf = xml.start_zoom_focus.as_ref().expect("start_zoom_focus");
				assert_eq!((zf.command.as_str(), zf.move_pos), ("focusPos", 120));
				reply_200_empty(req)
			})
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.move_lens(LensPart::Focus, 120).await.expect("ok");
	}

	#[tokio::test]
	async fn get_zoom_missing_ability_returns_err() {
		let mock = MockConnection::new().build().await;
		let cam = BcCamera::from_mock_connection(mock).await;
		let err = cam.get_zoom().await.expect_err("should fail");
		assert!(matches!(err, Error::MissingAbility { .. }));
	}

	#[tokio::test]
	async fn get_zoom_non_200_returns_err() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_GET_ZOOM_FOCUS)
			.reply_with(|req| reply_err_code(req, 500))
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("control", false).await;
		let err = cam.get_zoom().await.expect_err("should fail");
		assert!(matches!(
			err,
			Error::CameraServiceUnavailable { code: 500, .. }
		));
	}

	#[tokio::test]
	async fn get_zoom_missing_xml_returns_err() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_GET_ZOOM_FOCUS)
			.reply_with(|req| reply_200_xml(req, BcXml::default()))
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("control", false).await;
		let err = cam.get_zoom().await.expect_err("should fail");
		assert!(matches!(err, Error::UnintelligibleReply { .. }));
	}

	#[tokio::test]
	async fn zoom_to_clamps_and_sends() {
		// zoom_to first calls get_zoom to learn the min/max, then issues
		// MSG_ID_SET_ZOOM_FOCUS. Requested value 5000 clamps to max 2000.
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_GET_ZOOM_FOCUS)
			.reply_with(|req| {
				reply_200_xml(
					req,
					BcXml {
						ptz_zoom_focus: Some(PtzZoomFocus {
							version: "1.1".to_string(),
							channel_id: 0,
							zoom: HelperPosition {
								cur_pos: 1500,
								min_pos: 1000,
								max_pos: 2000,
							},
							focus: HelperPosition {
								cur_pos: 0,
								min_pos: 0,
								max_pos: 0,
							},
						}),
						..Default::default()
					},
				)
			})
			.expect_msg(MSG_ID_SET_ZOOM_FOCUS)
			.reply_with_xml(|req, xml| {
				let zf = xml
					.start_zoom_focus
					.as_ref()
					.expect("start_zoom_focus on SET");
				// Requested 5000 must clamp to max_pos=2000.
				assert_eq!(zf.move_pos, 2000);
				assert_eq!(zf.command, "zoomPos");
				assert_eq!(zf.channel_id, 0);
				reply_200_empty(req)
			})
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("control", true).await;
		cam.zoom_to(5000).await.expect("ok");
	}

	#[tokio::test]
	async fn zoom_to_non_200_on_set_returns_err() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_GET_ZOOM_FOCUS)
			.reply_with(|req| {
				reply_200_xml(
					req,
					BcXml {
						ptz_zoom_focus: Some(PtzZoomFocus {
							version: "1.1".to_string(),
							channel_id: 0,
							zoom: HelperPosition {
								cur_pos: 1500,
								min_pos: 1000,
								max_pos: 2000,
							},
							focus: HelperPosition {
								cur_pos: 0,
								min_pos: 0,
								max_pos: 0,
							},
						}),
						..Default::default()
					},
				)
			})
			.expect_msg(MSG_ID_SET_ZOOM_FOCUS)
			.reply_with(|req| reply_err_code(req, 500))
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("control", true).await;
		let err = cam.zoom_to(1500).await.expect_err("should fail");
		assert!(matches!(err, Error::UnintelligibleReply { .. }));
	}

	/// nvrlink patch: a refusal is reported as one, with its code.
	#[tokio::test]
	async fn get_ptz_preset_says_when_the_camera_refuses() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_GET_PTZ_PRESET)
			.reply_with(|req| reply_err_code(req, 405))
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("control", false).await;
		let err = cam.get_ptz_preset().await.expect_err("refused");
		assert!(
			matches!(err, Error::CameraServiceUnavailable { code: 405, .. }),
			"{err:?}"
		);
	}

	// nvrlink patch: what the camera does by itself.

	fn guard(on: u8, timeout: u32) -> String {
		format!(
			"<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<body>\n<PtzGuard version=\"1.1\">\n\
			 <channelId>0</channelId>\n<benable>{on}</benable>\n<bexistPos>1</bexistPos>\n\
			 <timeout>{timeout}</timeout>\n</PtzGuard>\n</body>\n"
		)
	}

	fn reads_guard(mock: MockConnectionBuilder, on: u8, timeout: u32) -> MockConnectionBuilder {
		mock.expect_msg(MSG_ID_GET_PTZ_GUARD)
			.reply_with(move |req| reply_200_xml(req, raw(guard(on, timeout))))
	}

	fn raw(xml: String) -> BcXml {
		BcXml {
			raw: Some(xml),
			..Default::default()
		}
	}

	/// Expect `msg_id` with exactly `xml`, and say yes.
	fn takes(mock: MockConnectionBuilder, msg_id: u32, xml: String) -> MockConnectionBuilder {
		mock.expect_msg(msg_id).reply_with_xml(move |req, got| {
			assert_eq!(got.raw.as_deref(), Some(xml.as_str()));
			reply_200_empty(req)
		})
	}

	/// reolink_aio's `xmls.PtzGuard`.
	fn sent(on: u8, command: &str, timeout: u32, save: u8) -> String {
		format!(
			"<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<body>\n<PtzGuard version=\"1.1\">\n\
			 <channelId>0</channelId>\n<benable>{on}</benable>\n<command>{command}</command>\n\
			 <timeout>{timeout}</timeout>\n<needSetPos>{save}</needSetPos>\n\
			 <imageName></imageName>\n</PtzGuard>\n</body>\n"
		)
	}

	async fn cam(mock: MockConnectionBuilder) -> BcCamera {
		BcCamera::from_mock_connection(mock.build().await).await
	}

	#[tokio::test]
	async fn the_guard_point_is_switched_and_keeps_its_time() {
		let mock = reads_guard(MockConnection::new(), 0, 90);
		let mock = takes(mock, MSG_ID_SET_PTZ_GUARD, sent(1, "setGrd", 90, 0));
		let cam = cam(reads_guard(mock, 1, 90)).await;
		let now = cam.change_ptz_guard(Some(true), None).await.unwrap();
		assert_eq!(now, guard(1, 90));
	}

	#[tokio::test]
	async fn the_guard_time_changes_and_the_switch_stays() {
		let mock = reads_guard(MockConnection::new(), 1, 90);
		let mock = takes(mock, MSG_ID_SET_PTZ_GUARD, sent(1, "setGrd", 30, 0));
		let cam = cam(reads_guard(mock, 1, 30)).await;
		cam.change_ptz_guard(None, Some(30)).await.unwrap();
	}

	#[tokio::test(start_paused = true)]
	async fn a_guard_change_the_camera_ignores_is_an_error() {
		let mock = reads_guard(MockConnection::new(), 0, 90);
		let mut mock = takes(mock, MSG_ID_SET_PTZ_GUARD, sent(1, "setGrd", 90, 0));
		for _ in crate::bc_protocol::settings::READ_BACK {
			mock = reads_guard(mock, 0, 90);
		}
		let e = cam(mock).await.change_ptz_guard(Some(true), None).await;
		assert!(matches!(e, Err(Error::SettingNotApplied { .. })), "{e:?}");
	}

	#[tokio::test]
	async fn saving_and_going_to_the_guard_point_leave_its_settings() {
		let mock = reads_guard(MockConnection::new(), 0, 45);
		let mock = takes(mock, MSG_ID_SET_PTZ_GUARD, sent(0, "setGrd", 45, 1));
		cam(mock).await.save_ptz_guard().await.unwrap();

		let mock = reads_guard(MockConnection::new(), 1, 45);
		let mock = takes(mock, MSG_ID_SET_PTZ_GUARD, sent(1, "toGrd", 45, 0));
		cam(mock).await.goto_ptz_guard().await.unwrap();
	}

	#[tokio::test(start_paused = true)]
	async fn a_guard_point_that_may_not_be_saved_is_not_reported_as_saved() {
		let mock = reads_guard(MockConnection::new(), 1, 45)
			.expect_msg(MSG_ID_SET_PTZ_GUARD)
			.reply_none();
		assert!(cam(mock).await.save_ptz_guard().await.is_err());
	}

	#[tokio::test]
	async fn a_patrol_starts_and_stops_by_its_number() {
		let sent = |command: &str| {
			format!(
				"<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<body>\n\
				 <PtzControl version=\"1.1\">\n<channelId>0</channelId>\n\
				 <command>{command}</command>\n<patrolId>3</patrolId>\n</PtzControl>\n</body>\n"
			)
		};
		let mock = takes(MockConnection::new(), MSG_ID_PTZ_CONTROL, sent("StartPatrol"));
		let mock = takes(mock, MSG_ID_PTZ_CONTROL, sent("StopPatrol"));
		let cam = cam(mock).await;
		cam.run_ptz_patrol(3, true).await.unwrap();
		cam.run_ptz_patrol(3, false).await.unwrap();
	}

	#[tokio::test]
	async fn calibrating_sends_no_body_and_a_refusal_is_reported() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_PTZ_CALIBRATE)
			.reply_with(|req| {
				let BcBody::ModernMsg(m) = &req.body else {
					panic!("a modern message")
				};
				assert_eq!(m.extension.as_ref().and_then(|e| e.channel_id), Some(0));
				assert!(m.payload.is_none());
				reply_200_empty(req)
			})
			.expect_msg(MSG_ID_PTZ_CALIBRATE)
			.reply_with(|req| reply_err_code(req, 400));
		let cam = cam(mock).await;
		cam.calibrate_ptz().await.unwrap();
		assert!(matches!(
			cam.calibrate_ptz().await,
			Err(Error::CameraServiceUnavailable { code: 400, .. })
		));
	}

	#[tokio::test]
	async fn auto_tracking_changes_only_its_switch() {
		// As in neolink's dissector/messages.md.
		let cfg = |on: u8| {
			format!(
				"<body>\n<AiCfg version=\"1.1\">\n<channelId>0</channelId>\n\
				 <smartTrack>{on}</smartTrack>\n<smartTrackMode>2</smartTrackMode>\n\
				 <detectType>people,vehicle,dog_cat</detectType>\n</AiCfg>\n</body>\n"
			)
		};
		let reads = |mock: MockConnectionBuilder, on: u8| {
			mock.expect_msg(MSG_ID_GET_AI_CFG)
				.reply_with(move |req| reply_200_xml(req, raw(cfg(on))))
		};
		let mock = takes(reads(MockConnection::new(), 0), MSG_ID_SET_AI_CFG, cfg(1));
		let cam = cam(reads(mock, 1)).await;
		let edit = [("AiCfg/smartTrack", "1".to_owned())];
		cam.change_setting(MSG_ID_GET_AI_CFG, MSG_ID_SET_AI_CFG, &edit)
			.await
			.unwrap();
	}
}
