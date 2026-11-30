//! nvrlink: live alarm state of every channel of an NVR, from its `AlarmEventList`
//! pushes (msg 33). One push lists every channel with its motion status and AI type, so a
//! single subscription per NVR covers all cameras (unlike `listen_on_motion`, which
//! follows one channel and reduces everything to start / stop).

use super::{BcCamera, Error, Result};
use crate::bc::{model::*, xml::*};
use tokio::sync::mpsc::{channel, Receiver};

/// One channel's alarm state in a push.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlarmUpdate {
	/// 0-based NVR channel.
	pub channel: u8,
	/// Motion detected (`status` other than `none`).
	pub motion: bool,
	/// AI detections, e.g. `people`, `vehicle`, `dog_cat` (`AItype`, split on commas).
	pub ai: Vec<String>,
}

/// The per-channel states in an `AlarmEventList`.
pub fn alarm_updates(list: &AlarmEventList) -> Vec<AlarmUpdate> {
	let active = |s: &str| {
		let s = s.trim();
		!s.is_empty() && s != "none"
	};
	list.alarm_events
		.iter()
		.map(|e| AlarmUpdate {
			channel: e.channel_id,
			motion: active(&e.status),
			ai: e
				.ai_type
				.as_deref()
				.unwrap_or("")
				.split(',')
				.map(str::trim)
				.filter(|t| active(t))
				.map(str::to_owned)
				.collect(),
		})
		.collect()
}

impl BcCamera {
	/// Follow the NVR's alarm pushes. Every received push yields the state of each channel
	/// it lists; an error (e.g. the connection dropped) ends the stream.
	pub async fn listen_alarms(&self) -> Result<Receiver<Result<Vec<AlarmUpdate>>>> {
		let connection = self.get_connection();
		let (tx, rx) = channel(32);
		let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<()>>();
		tokio::spawn(async move {
			let mut sub = match connection.subscribe_to_id(MSG_ID_MOTION).await {
				Ok(s) => {
					let _ = ready_tx.send(Ok(()));
					s
				}
				Err(e) => {
					let _ = ready_tx.send(Err(e));
					return;
				}
			};
			loop {
				let item = match sub.recv().await {
					Ok(msg) => match msg.body {
						BcBody::ModernMsg(ModernMsg {
							payload:
								Some(BcPayloads::BcXml(BcXml {
									alarm_event_list: Some(list),
									..
								})),
							..
						}) => Ok(alarm_updates(&list)),
						_ => continue,
					},
					Err(e) => Err(e),
				};
				let end = item.is_err();
				if tx.send(item).await.is_err() || end {
					break;
				}
			}
		});
		ready_rx.await.map_err(|_| Error::DroppedConnection)??;
		// Ask for the pushes. Some NVRs push to every session anyway, so a refusal is not
		// fatal; the caller notices if nothing ever arrives.
		if let Err(e) = self.start_motion_query().await {
			log::debug!("motion request refused: {e}");
		}
		Ok(rx)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn event(ch: u8, status: &str, ai: Option<&str>) -> AlarmEvent {
		AlarmEvent {
			version: "1.1".into(),
			channel_id: ch,
			status: status.into(),
			ai_type: ai.map(Into::into),
			recording: 0,
			timeStamp: 0,
		}
	}

	#[test]
	fn idle_motion_and_ai() {
		let list = AlarmEventList {
			version: "1.1".into(),
			alarm_events: vec![
				event(0, "none", Some("none")),
				event(1, "MD", Some("none")),
				event(2, "MD", Some("people,vehicle")),
				event(3, "none", Some(" dog_cat ")),
				event(4, "", None),
			],
		};
		let u = alarm_updates(&list);
		assert_eq!(u.len(), 5);
		assert!(!u[0].motion && u[0].ai.is_empty());
		assert!(u[1].motion && u[1].ai.is_empty());
		assert_eq!(u[2].ai, vec!["people", "vehicle"]);
		assert!(!u[3].motion);
		assert_eq!(u[3].ai, vec!["dog_cat"]);
		assert!(!u[4].motion && u[4].ai.is_empty());
	}

	#[test]
	fn parses_the_captured_push_shape() {
		let sample = r#"<?xml version="1.0" encoding="UTF-8" ?>
<body>
<AlarmEventList version="1.1">
<AlarmEvent version="1.1">
<channelId>0</channelId>
<status>none</status>
<AItype>none</AItype>
<recording>0</recording>
<timeStamp>0</timeStamp>
</AlarmEvent>
<AlarmEvent version="1.1">
<channelId>1</channelId>
<status>MD</status>
<AItype>people</AItype>
<recording>1</recording>
<timeStamp>0</timeStamp>
</AlarmEvent>
</AlarmEventList>
</body>
"#;
		let xml = BcXml::try_parse(sample.as_bytes()).unwrap();
		let u = alarm_updates(&xml.alarm_event_list.unwrap());
		assert_eq!(
			u,
			vec![
				AlarmUpdate {
					channel: 0,
					motion: false,
					ai: vec![]
				},
				AlarmUpdate {
					channel: 1,
					motion: true,
					ai: vec!["people".into()]
				},
			]
		);
	}
}
