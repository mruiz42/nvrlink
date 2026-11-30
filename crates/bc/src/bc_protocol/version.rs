use super::{BcCamera, Error, Result};
use crate::bc::{model::*, xml::*};

#[cfg(test)]
use crate::bc_protocol::connection::mock::{reply_200_xml, MockConnection};

impl BcCamera {
	/// nvrlink patch: the camera on NVR channel `channel` (msg 318): its name and model,
	/// as the official apps ask for them. Any logged-in connection to the NVR can ask
	/// about any channel.
	pub async fn channel_info(&self, channel: u8) -> Result<VersionInfo> {
		let connection = self.get_connection();
		let msg_num = self.new_message_num();
		let mut sub = connection.subscribe(MSG_ID_CHANNEL_INFO, msg_num).await?;
		let msg = Bc::new_from_ext(
			BcMeta {
				msg_id: MSG_ID_CHANNEL_INFO,
				channel_id: self.channel_id,
				msg_num,
				stream_type: 0,
				response_code: 0,
				class: 0x6414,
			},
			Extension {
				version: xml_ver(),
				channel_id: Some(channel),
				chn_type: Some(0),
				..Default::default()
			},
		);
		sub.send(msg).await?;
		let reply = sub.recv().await?;
		if reply.meta.response_code != 200 {
			return Err(Error::CameraServiceUnavailable {
				id: reply.meta.msg_id,
				code: reply.meta.response_code,
			});
		}
		match reply.body {
			BcBody::ModernMsg(ModernMsg {
				payload:
					Some(BcPayloads::BcXml(BcXml {
						version_info: Some(info),
						..
					})),
				..
			}) => Ok(info),
			other => Err(Error::UnintelligibleReply {
				reply: std::sync::Arc::new(Bc {
					meta: reply.meta,
					body: other,
				}),
				why: "Expected a VersionInfo message",
			}),
		}
	}

	/// Request the [VersionInfo] xml
	pub async fn version(&self) -> Result<VersionInfo> {
		self.has_ability_ro("version").await?;
		let connection = self.get_connection();
		let msg_num = self.new_message_num();
		let mut sub_version = connection.subscribe(MSG_ID_VERSION, msg_num).await?;

		let version = Bc {
			meta: BcMeta {
				msg_id: MSG_ID_VERSION,
				channel_id: self.channel_id,
				msg_num,
				stream_type: 0,
				response_code: 0,
				class: 0x6414, // IDK why
			},
			body: BcBody::ModernMsg(ModernMsg {
				..Default::default()
			}),
		};

		sub_version.send(version).await?;

		let modern_reply = sub_version.recv().await?;
		if modern_reply.meta.response_code != 200 {
			return Err(Error::CameraServiceUnavailable {
				id: modern_reply.meta.msg_id,
				code: modern_reply.meta.response_code,
			});
		}
		let version_info;
		match modern_reply.body {
			BcBody::ModernMsg(ModernMsg {
				payload:
					Some(BcPayloads::BcXml(BcXml {
						version_info: Some(info),
						..
					})),
				..
			}) => {
				version_info = info;
			}
			_ => {
				return Err(Error::UnintelligibleReply {
					reply: std::sync::Arc::new(modern_reply),
					why: "Expected a VersionInfo message",
				})
			}
		}

		Ok(version_info)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn version_happy_path_parses_reply() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_VERSION)
			.reply_with(|req| {
				reply_200_xml(
					req,
					BcXml {
						version_info: Some(VersionInfo {
							name: "Argus".to_string(),
							firmwareVersion: "v3.0.0.5649_25111355".to_string(),
							..Default::default()
						}),
						..Default::default()
					},
				)
			})
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("version", false).await;
		let info = cam.version().await.expect("ok");
		assert_eq!(info.name, "Argus");
		assert_eq!(info.firmwareVersion, "v3.0.0.5649_25111355");
	}

	#[test]
	fn channel_info_request_matches_official_app() {
		// Shape from a capture of the official app (nvrlink).
		let ext = Extension {
			version: xml_ver(),
			channel_id: Some(1),
			chn_type: Some(0),
			..Default::default()
		};
		let xml = String::from_utf8(ext.serialize(vec![]).unwrap()).unwrap();
		assert!(
			xml.contains(
				r#"<Extension version="1.1"><channelId>1</channelId><chnType>0</chnType></Extension>"#
			),
			"{xml}"
		);
	}

	#[test]
	fn channel_info_reply_parses() {
		// Reply shape from the capture, with placeholder values.
		let sample = r#"<?xml version="1.0" encoding="UTF-8" ?>
<body>
<VersionInfo version="1.1">
<channelId>1</channelId>
<name>Camera A</name>
<type>RLC-000A</type>
<serialNumber>00000000000000</serialNumber>
<buildDay>build 23021503</buildDay>
<hardwareVersion>IPC_TEST</hardwareVersion>
<cfgVersion>v3.1.0.0</cfgVersion>
<firmwareVersion>v3.1.0.0000_00000000</firmwareVersion>
<detail>IPC_TEST_DETAIL</detail>
<IEClient>IEClient</IEClient>
<pakSuffix>pak</pakSuffix>
<helpVersion>blackPointsLevel=0</helpVersion>
</VersionInfo>
</body>
"#;
		let xml = BcXml::try_parse(sample.as_bytes()).expect("parse");
		let info = xml.version_info.expect("VersionInfo");
		assert_eq!(info.name, "Camera A");
		assert_eq!(info.model.as_deref(), Some("RLC-000A"));
	}

	#[tokio::test]
	async fn channel_info_round_trip() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_CHANNEL_INFO)
			.reply_with(|req| {
				reply_200_xml(
					req,
					BcXml {
						version_info: Some(VersionInfo {
							name: "Camera B".to_string(),
							model: Some("B000".into()),
							..Default::default()
						}),
						..Default::default()
					},
				)
			})
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		let info = cam.channel_info(3).await.expect("ok");
		assert_eq!(info.name, "Camera B");
	}

	#[tokio::test]
	async fn version_missing_ability_returns_err() {
		// No ability granted; MissingAbility fires before a request
		// is ever sent, so we build an empty-script mock.
		let mock = MockConnection::new().build().await;
		let cam = BcCamera::from_mock_connection(mock).await;
		let err = cam.version().await.expect_err("should fail");
		assert!(matches!(err, Error::MissingAbility { .. }));
	}

	#[tokio::test]
	async fn version_non_200_returns_service_unavailable() {
		use crate::bc_protocol::connection::mock::reply_err_code;
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_VERSION)
			.reply_with(|req| reply_err_code(req, 500))
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("version", false).await;
		let err = cam.version().await.expect_err("non-200 should error");
		assert!(matches!(
			err,
			Error::CameraServiceUnavailable { code: 500, .. }
		));
	}

	#[tokio::test]
	async fn version_missing_version_info_payload_returns_unintelligible() {
		// 200 reply but no VersionInfo → UnintelligibleReply path.
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_VERSION)
			.reply_with(|req| reply_200_xml(req, BcXml::default()))
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("version", false).await;
		let err = cam.version().await.expect_err("missing info → err");
		assert!(matches!(err, Error::UnintelligibleReply { .. }));
	}
}
