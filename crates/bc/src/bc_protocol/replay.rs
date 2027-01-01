//! nvrlink: playback of recordings stored on an NVR (or a camera's SD card).
//!
//! The message flow was learned from captures of the official app talking to a
//! Reolink NVR (RLN16-410, firmware 3.3):
//!
//! - calendar: `MSG_ID_RECORD_DAYS` with a date range → the days that have recordings
//! - search: `FILE_SEARCH_START` (returns a handle) → `FILE_SEARCH_NEXT` until no new
//!   files → `FILE_SEARCH_END`
//! - play: `REPLAY_SEEK` (position + a sequence tag) → `REPLAY_OPEN` (file name) →
//!   `REPLAY_START`, whose reply streams BcMedia exactly like live video. Data packets
//!   carry the sequence tag where other messages have the response code and class.
//! - stop: `REPLAY_STOP` (file name)
//! - download: `REPLAY_DOWNLOAD` with a time range → size, then BcMedia;
//!   `REPLAY_DOWNLOAD_STOP` ends one early (from reolink_aio, which also says that an NVR
//!   does only one download at a time, whatever the channel)
//!
//! `channelId` counts from 0 like everywhere else. `ReplaySeek` carries 0 even when another
//! channel is played (the official app does the same), so it is not the camera channel.

use super::{BcCamera, Error, Result, StreamData, StreamKind};
use crate::bc::{model::*, xml::*};
use futures::stream::StreamExt;
use tokio::sync::mpsc::channel;
use tokio::task;
use tokio_util::sync::CancellationToken;

/// A recording found by [BcCamera::search_recordings].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recording {
	/// Name used to open the recording
	pub name: String,
	/// First moment covered
	pub start: XmlTime,
	/// Last moment covered
	pub end: XmlTime,
	/// Size in bytes
	pub size: u64,
	/// Why it was recorded: "sched", "md" (motion), "people", "vehicle", …
	pub record_types: Vec<String>,
	/// Whether it has an audio track
	pub has_audio: bool,
	/// Main or sub stream
	pub stream: StreamKind,
}

/// The official app's `recordType` string (it lists fewer types than `fileRecordType`).
const RECORD_TYPE_STRING: &str = "manual, sched, io, md, people, face, vehicle, dog_cat, \
	visitor, other, package, crossline, intrusion, loitering, legacy, loss, ";

/// The official app's alarm search `alarmType` string.
const ALARM_TYPE_STRING: &str = "md, pir, other, package, io, people, face, vehicle, dog_cat, \
	visitor, cry, sound, crossline, intrude, loitering, legacy, loss, ";

/// The official app's alarm search `eventAlarmType` list.
const ALL_ALARM_TYPES: &[&str] = &[
	"md",
	"pir",
	"other",
	"io",
	"people",
	"face",
	"vehicle",
	"dog_cat",
	"visitor",
	"cry",
	"sound",
	"crossline",
	"intrude",
	"loitering",
	"legacy",
	"loss",
	"answer",
	"unlock",
	"nonmotorveh",
	"tamper",
	"lmsg",
	"customAi",
];

/// Every record type the official app asks for.
const ALL_RECORD_TYPES: &[&str] = &[
	"manual",
	"sched",
	"io",
	"md",
	"people",
	"face",
	"vehicle",
	"dog_cat",
	"visitor",
	"other",
	"package",
	"crossline",
	"intrusion",
	"loitering",
	"legacy",
	"loss",
	"answer",
	"nonmotorveh",
];

fn stream_name(s: StreamKind) -> &'static str {
	match s {
		StreamKind::Main => "mainStream",
		StreamKind::Sub | StreamKind::Extern => "subStream",
	}
}

fn request(item: FileInfoRequest) -> BcXml {
	BcXml {
		file_info_request: Some(FileInfoRequestList {
			version: xml_ver(),
			item,
		}),
		..Default::default()
	}
}

fn recording_from(f: FileInfo) -> Option<Recording> {
	let name = f.name.filter(|n| !n.is_empty())?;
	let size = f.size_l.unwrap_or(0) + (f.size_h.unwrap_or(0) << 32);
	Some(Recording {
		name,
		start: f.start_time?,
		end: f.end_time?,
		size,
		record_types: f
			.record_type
			.unwrap_or_default()
			.split(',')
			.map(|t| t.trim().to_owned())
			.filter(|t| !t.is_empty())
			.collect(),
		has_audio: f.contains_audio == Some(1),
		stream: if f.stream_type.as_deref() == Some("subStream") {
			StreamKind::Sub
		} else {
			StreamKind::Main
		},
	})
}

/// A sequence tag for a playback session (any value distinct per session works).
fn new_seq() -> u32 {
	use std::sync::atomic::{AtomicU32, Ordering};
	use std::time::{SystemTime, UNIX_EPOCH};
	// nvrlink patch: time-based like the official app, but never the same twice (several
	// playbacks often start in the same millisecond on one shared connection).
	static LAST: AtomicU32 = AtomicU32::new(0);
	let t = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default();
	let now = (t.as_secs() as u32).wrapping_mul(1000).wrapping_add(t.subsec_millis()) & 0x7fff_ffff;
	let mut prev = LAST.load(Ordering::Relaxed);
	loop {
		let next = if now > prev { now } else { (prev + 1) & 0x7fff_ffff };
		match LAST.compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed) {
			Ok(_) => return next,
			Err(p) => prev = p,
		}
	}
}

impl BcCamera {
	fn replay_meta(&self, msg_id: u32, msg_num: u16) -> BcMeta {
		BcMeta {
			msg_id,
			channel_id: self.channel_id,
			msg_num,
			stream_type: 0,
			response_code: 0,
			class: 0x6414,
		}
	}

	/// Send one XML request and wait for its 200 reply.
	async fn replay_request(&self, msg_id: u32, msg_num: u16, xml: BcXml) -> Result<Bc> {
		let connection = self.get_connection();
		let mut sub = connection.subscribe(msg_id, msg_num).await?;
		sub.send(Bc::new_from_xml(self.replay_meta(msg_id, msg_num), xml))
			.await?;
		let reply = sub.recv().await?;
		if reply.meta.response_code != 200 {
			return Err(Error::CameraServiceUnavailable {
				id: reply.meta.msg_id,
				code: reply.meta.response_code,
			});
		}
		Ok(reply)
	}

	/// Days of the month (1-31) between `start` and `end` that have recordings on this
	/// camera's channel.
	pub async fn record_days(&self, start: XmlTime, end: XmlTime) -> Result<Vec<u32>> {
		let xml = BcXml {
			day_records: Some(DayRecords {
				version: xml_ver(),
				start_time: start,
				end_time: end,
				day_record_list: DayRecordList {
					items: vec![DayRecord {
						index: 0,
						channel_id: self.channel_id,
						day_type_list: None,
					}],
				},
			}),
			..Default::default()
		};
		let reply = self
			.replay_request(MSG_ID_RECORD_DAYS, self.new_message_num(), xml)
			.await?;
		let Some(d) = reply_xml(&reply).and_then(|x| x.day_records.clone()) else {
			return Ok(vec![]);
		};
		let mut days: Vec<u32> = d
			.day_record_list
			.items
			.into_iter()
			.filter_map(|r| r.day_type_list)
			.flat_map(|l| l.items.into_iter().map(|t| t.index))
			.collect();
		days.sort_unstable();
		days.dedup();
		Ok(days)
	}

	/// Recordings on this camera's channel that overlap `start..end`, of the given stream,
	/// sorted by start time.
	pub async fn search_recordings(
		&self,
		stream: StreamKind,
		start: XmlTime,
		end: XmlTime,
	) -> Result<Vec<Recording>> {
		let channel = self.channel_id;
		let msg_num = self.new_message_num();
		let begin = request(FileInfoRequest::SearchStart {
			search_ai_track: 0,
			channel_id: channel,
			stream_type: stream_name(stream).into(),
			record_type: RECORD_TYPE_STRING.into(),
			file_record_type: FileRecordType {
				items: ALL_RECORD_TYPES.iter().map(|t| t.to_string()).collect(),
			},
			start_time: start,
			end_time: end,
		});
		let reply = self
			.replay_request(MSG_ID_FILE_SEARCH_START, msg_num, begin)
			.await?;
		let handle = reply_files(&reply)
			.into_iter()
			.find_map(|f| f.handle)
			.unwrap_or(0);
		let batch_req = || {
			request(FileInfoRequest::SearchHandle {
				channel_id: channel,
				search_ai_track: 0,
				handle,
			})
		};

		let mut found: Vec<Recording> = Vec::new();
		let mut result = Ok(());
		// Fetch batches until the device has nothing new (bounded, in case it repeats).
		for _ in 0..64 {
			let reply = match self
				.replay_request(MSG_ID_FILE_SEARCH_NEXT, msg_num, batch_req())
				.await
			{
				Ok(r) => r,
				// A non-200 here means "no more results" on some firmwares.
				Err(Error::CameraServiceUnavailable { .. }) => break,
				Err(e) => {
					result = Err(e);
					break;
				}
			};
			let before = found.len();
			for r in reply_files(&reply).into_iter().filter_map(recording_from) {
				if !found.iter().any(|f| f.name == r.name && f.stream == r.stream) {
					found.push(r);
				}
			}
			if found.len() == before {
				break;
			}
		}
		// Always end the search so the device can free it.
		let _ = self
			.replay_request(MSG_ID_FILE_SEARCH_END, msg_num, batch_req())
			.await;
		result?;

		found.retain(|r| r.stream == stream && r.end >= start && r.start <= end);
		found.sort_by(|a, b| a.start.cmp(&b.start));
		Ok(found)
	}

	/// Alarm (motion / AI) intervals on this channel between `start` and `end`.
	pub async fn search_alarms(&self, start: XmlTime, end: XmlTime) -> Result<Vec<AlarmVideo>> {
		self.search_alarms_on(self.channel_id, start, end).await
	}

	/// [`search_alarms`](Self::search_alarms) for any NVR channel, over this connection.
	pub async fn search_alarms_on(
		&self,
		channel: u8,
		start: XmlTime,
		end: XmlTime,
	) -> Result<Vec<AlarmVideo>> {
		let msg_num = self.new_message_num();
		let ext = Extension {
			version: xml_ver(),
			channel_id: Some(channel),
			..Default::default()
		};
		let find = |file_handle: Option<u32>| FindAlarmVideo {
			version: xml_ver(),
			channel_id: channel,
			file_handle,
			..Default::default()
		};
		let start_req = BcXml {
			find_alarm_video: Some(FindAlarmVideo {
				stream_type: Some(0),
				not_search_video: Some(0),
				start_time: Some(start),
				end_time: Some(end),
				alarm_type: Some(ALARM_TYPE_STRING.into()),
				event_alarm_type: Some(FileRecordType {
					items: ALL_ALARM_TYPES.iter().map(|t| t.to_string()).collect(),
				}),
				..find(None)
			}),
			..Default::default()
		};
		let send = |msg_id: u32, xml: BcXml| {
			let ext = ext.clone();
			async move {
				let connection = self.get_connection();
				let mut sub = connection.subscribe(msg_id, msg_num).await?;
				sub.send(Bc::new_from_ext_xml(self.replay_meta(msg_id, msg_num), ext, xml))
					.await?;
				let reply = sub.recv().await?;
				if reply.meta.response_code != 200 {
					return Err(Error::CameraServiceUnavailable {
						id: reply.meta.msg_id,
						code: reply.meta.response_code,
					});
				}
				Ok(reply)
			}
		};
		let reply = send(MSG_ID_ALARM_SEARCH_START, start_req).await?;
		let handle = reply_xml(&reply)
			.and_then(|x| x.find_alarm_video.as_ref())
			.and_then(|f| f.file_handle)
			.unwrap_or(0);
		let handle_req = || BcXml {
			find_alarm_video: Some(find(Some(handle))),
			..Default::default()
		};
		let mut out = Vec::new();
		let mut result = Ok(());
		for _ in 0..64 {
			match send(MSG_ID_ALARM_SEARCH_NEXT, handle_req()).await {
				Ok(r) => {
					let Some(info) = reply_xml(&r).and_then(|x| x.alarm_video_info.clone()) else {
						break;
					};
					let n = info.list.items.len();
					out.extend(info.list.items);
					if info.finished == 1 || n == 0 {
						break;
					}
				}
				Err(Error::CameraServiceUnavailable { .. }) => break,
				Err(e) => {
					result = Err(e);
					break;
				}
			}
		}
		let _ = send(MSG_ID_ALARM_SEARCH_END, handle_req()).await;
		result.map(|()| out)
	}

	/// Play `recording` from `from` at `speed` (1 = normal). Frames arrive through the
	/// returned [StreamData] like live video; dropping it stops playback.
	///
	/// `from` goes in the seek message; the play message carries the recording's start,
	/// as the official app does.
	pub async fn start_replay(
		&self,
		recording: &Recording,
		from: XmlTime,
		speed: u32,
		buffer_size: usize,
	) -> Result<StreamData> {
		self.start_replay_seeking(recording, from, speed, buffer_size, self.channel_id)
			.await
	}

	/// [`BcCamera::start_replay`] with the channel named in its seek message (nvrlink
	/// patch). The library used to send 0 whatever the channel, which only works while each
	/// channel has a connection of its own; kept selectable for the probe.
	pub async fn start_replay_seeking(
		&self,
		recording: &Recording,
		from: XmlTime,
		speed: u32,
		mut buffer_size: usize,
		seek_channel: u8,
	) -> Result<StreamData> {
		if buffer_size == 0 {
			buffer_size = 100;
		}
		let channel = self.channel_id;
		let msg_num = self.new_message_num();
		let stream = stream_name(recording.stream).to_owned();
		let name = recording.name.clone();

		self.replay_request(
			MSG_ID_REPLAY_SEEK,
			self.new_message_num(),
			BcXml {
				replay_seek: Some(ReplaySeek {
					version: xml_ver(),
					channel_id: seek_channel,
					seq: new_seq(),
					seek_time: from,
				}),
				..Default::default()
			},
		)
		.await?;
		self.replay_request(
			MSG_ID_REPLAY_OPEN,
			msg_num,
			request(FileInfoRequest::Open {
				channel_id: channel,
				name: name.clone(),
				support_sub: 0,
				play_speed: speed,
				stream_type: stream.clone(),
			}),
		)
		.await?;

		let start = Bc::new_from_xml(
			self.replay_meta(MSG_ID_REPLAY_START, msg_num),
			// The official app always plays from the recording's own start time; the
			// position comes from the preceding REPLAY_SEEK.
			request(FileInfoRequest::Play {
				channel_id: channel,
				support_sub: 0,
				stream_type: stream.clone(),
				start_time: recording.start,
				play_speed: speed,
			}),
		);
		let stop = Bc::new_from_xml(
			self.replay_meta(MSG_ID_REPLAY_STOP, msg_num),
			request(FileInfoRequest::Stop {
				channel_id: channel,
				name,
				stream_type: stream,
			}),
		);
		self.stream_command(MSG_ID_REPLAY_START, msg_num, start, Some(stop), buffer_size)
			.await
	}

	/// Download `start..end` of this channel's `stream`, cut by the device. Returns the
	/// announced size in bytes and the BcMedia stream.
	pub async fn download_range(
		&self,
		stream: StreamKind,
		start: XmlTime,
		end: XmlTime,
		mut buffer_size: usize,
	) -> Result<(u64, StreamData)> {
		if buffer_size == 0 {
			buffer_size = 100;
		}
		let msg_num = self.new_message_num();
		let req = Bc::new_from_xml(
			self.replay_meta(MSG_ID_REPLAY_DOWNLOAD, msg_num),
			request(FileInfoRequest::Download {
				channel_id: self.channel_id,
				support_sub: 0,
				stream_type: stream_name(stream).into(),
				start_time: start,
				end_time: end,
			}),
		);
		let (size_tx, size_rx) = tokio::sync::oneshot::channel();
		let data = self
			.stream_command_with(
				MSG_ID_REPLAY_DOWNLOAD,
				msg_num,
				req,
				None,
				buffer_size,
				Some(size_tx),
			)
			.await?;
		let size = size_rx.await.unwrap_or(0);
		Ok((size, data))
	}

	/// Tell the device to stop a download of this channel that isn't finished, and wait a
	/// moment for its answer (nvrlink patch). Without it the device goes on sending.
	pub async fn stop_download(&self) {
		let meta = self.replay_meta(MSG_ID_REPLAY_DOWNLOAD_STOP, self.new_message_num());
		let channel = Extension {
			channel_id: Some(self.channel_id),
			..Default::default()
		};
		let stop = Bc::new_from_ext(meta, channel);
		let _ = self.get_connection().send_stop(stop).await;
	}

	async fn stream_command(
		&self,
		msg_id: u32,
		msg_num: u16,
		request: Bc,
		stop: Option<Bc>,
		buffer_size: usize,
	) -> Result<StreamData> {
		self.stream_command_with(msg_id, msg_num, request, stop, buffer_size, None)
			.await
	}

	/// Send `request`, check its 200 reply, then forward the BcMedia that follows on the
	/// same message id. `stop` is sent (best effort) when the stream ends or is dropped.
	/// `size_tx` receives the size announced in the first reply, if any.
	async fn stream_command_with(
		&self,
		msg_id: u32,
		msg_num: u16,
		request: Bc,
		stop: Option<Bc>,
		buffer_size: usize,
		size_tx: Option<tokio::sync::oneshot::Sender<u64>>,
	) -> Result<StreamData> {
		let connection = self.get_connection();
		let (tx, rx) = channel(buffer_size);
		let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<()>>();
		let abort = CancellationToken::new();
		let abort_task = abort.clone();
		let handle = task::spawn(async move {
			let started: Result<_> = async {
				let mut sub = connection.subscribe(msg_id, msg_num).await?;
				sub.send(request).await?;
				let reply = sub.recv().await?;
				if reply.meta.response_code != 200 {
					return Err(Error::CameraServiceUnavailable {
						id: reply.meta.msg_id,
						code: reply.meta.response_code,
					});
				}
				Ok((sub, reply))
			}
			.await;
			let (mut sub, reply) = match started {
				Ok(v) => {
					let _ = ready_tx.send(Ok(()));
					v
				}
				Err(e) => {
					// The recording was opened for this: without a stop it stays open on
					// the device, which has room for only a few (nvrlink patch).
					if let Some(stop) = stop {
						let _ = connection.send_stop(stop).await;
					}
					let _ = ready_tx.send(Err(e));
					return Ok(());
				}
			};
			if let Some(tx) = size_tx {
				let size = reply_files(&reply)
					.first()
					.map(|f| f.size_l.unwrap_or(0) + (f.size_h.unwrap_or(0) << 32))
					.unwrap_or(0);
				let _ = tx.send(size);
			}
			// The first reply may itself carry media (playback sends the stream info header).
			let first = match reply.body {
				BcBody::ModernMsg(ModernMsg {
					payload: Some(BcPayloads::Binary(b)),
					..
				}) => Some(b),
				_ => None,
			};
			{
				let chunks =
					futures::stream::iter(first.map(Ok::<Vec<u8>, std::io::Error>)).chain(sub.payload_stream());
				let mut media = Box::pin(media_stream(chunks));
				tokio::select! {
					_ = abort_task.cancelled() => {},
					_ = async {
						while let Some(m) = media.next().await {
							if tx.send(m).await.is_err() {
								break;
							}
						}
					} => {}
				}
			}
			drop(sub);
			if let Some(stop) = stop {
				let _ = connection.send_stop(stop).await;
			}
			Ok(())
		});
		match ready_rx.await {
			Ok(Ok(())) => Ok(StreamData::from_parts(handle, rx, abort)),
			Ok(Err(e)) => Err(e),
			Err(_) => Err(Error::Other("stream task ended before replying")),
		}
	}
}

/// Parse BcMedia out of a stream of payload chunks. Like the live-view codec, this skips to
/// the next packet magic on a parse error: downloads carry a non-media block after the stream
/// info, and the media continues right after it.
fn media_stream<'a, S>(
	chunks: S,
) -> impl futures::Stream<Item = Result<crate::bcmedia::model::BcMedia>> + 'a
where
	S: futures::Stream<Item = std::io::Result<Vec<u8>>> + Unpin + Send + 'a,
{
	use crate::bcmedia::{codex::find_media_start, model::BcMedia};
	let state = (chunks, bytes::BytesMut::new(), 0usize);
	futures::stream::unfold(state, |(mut chunks, mut buf, mut skipped)| async move {
		loop {
			if !buf.is_empty() {
				match BcMedia::deserialize(&mut buf) {
					Ok(m) => {
						if skipped > 0 {
							log::debug!("media stream: skipped {skipped} unparseable bytes");
							skipped = 0;
						}
						return Some((Ok(m), (chunks, buf, skipped)));
					}
					Err(Error::NomIncomplete(_)) => {}
					Err(_) => {
						// Resynchronise on the next packet magic (or keep the last few bytes
						// in case a magic straddles chunks).
						let next = find_media_start(&buf[1..]).map(|p| p + 1);
						let drop = next.unwrap_or(buf.len().saturating_sub(3));
						skipped += drop;
						let _ = buf.split_to(drop);
						if next.is_some() {
							continue;
						}
					}
				}
			}
			match chunks.next().await {
				Some(Ok(c)) => buf.extend_from_slice(&c),
				Some(Err(e)) => return Some((Err(Error::from(e)), (chunks, buf, skipped))),
				None => return None,
			}
		}
	})
}

fn reply_xml(reply: &Bc) -> Option<&BcXml> {
	match &reply.body {
		BcBody::ModernMsg(ModernMsg {
			payload: Some(BcPayloads::BcXml(x)),
			..
		}) => Some(x),
		_ => None,
	}
}

fn reply_files(reply: &Bc) -> Vec<FileInfo> {
	reply_xml(reply)
		.and_then(|x| x.file_info_list.as_ref())
		.map(|l| l.items.clone())
		.unwrap_or_default()
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::bcmedia::codex::find_media_start;

	fn t(y: i32, mo: u8, d: u8, h: u8, mi: u8, s: u8) -> XmlTime {
		XmlTime {
			year: y,
			month: mo,
			day: d,
			hour: h,
			minute: mi,
			second: s,
		}
	}

	#[tokio::test]
	async fn a_refused_start_closes_the_recording_again() {
		use crate::bc_protocol::connection::mock::{reply_200_empty, reply_err_code, MockConnection};
		use std::sync::{
			atomic::{AtomicBool, Ordering},
			Arc,
		};
		let stopped = Arc::new(AtomicBool::new(false));
		let seen = stopped.clone();
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_REPLAY_SEEK)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_REPLAY_OPEN)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_REPLAY_START)
			.reply_with(|req| reply_err_code(req, 503))
			.expect_msg(MSG_ID_REPLAY_STOP)
			.reply_with(move |req| {
				seen.store(true, Ordering::SeqCst);
				reply_200_empty(req)
			})
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		let recording = Recording {
			name: "rec".into(),
			start: t(2026, 11, 30, 15, 8, 0),
			end: t(2026, 11, 30, 15, 8, 24),
			size: 0,
			record_types: vec![],
			has_audio: false,
			stream: StreamKind::Sub,
		};
		let refused = cam.start_replay(&recording, recording.start, 1, 0).await;
		assert!(matches!(
			refused,
			Err(Error::CameraServiceUnavailable { code: 503, .. })
		));
		assert!(
			stopped.load(Ordering::SeqCst),
			"the recording was left open on the device"
		);
	}

	#[tokio::test]
	async fn a_download_is_stopped_by_its_channel_alone() {
		use crate::bc_protocol::connection::mock::{reply_200_empty, MockConnection};
		let sent = std::sync::Arc::new(std::sync::Mutex::new(None));
		let seen = sent.clone();
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_REPLAY_DOWNLOAD_STOP)
			.reply_with(move |req| {
				let BcBody::ModernMsg(m) = &req.body else {
					panic!("a modern message");
				};
				let channel = m.extension.as_ref().and_then(|e| e.channel_id);
				let what = (req.meta.msg_id, req.meta.class, channel);
				*seen.lock().unwrap() = Some((what, m.payload.is_none()));
				reply_200_empty(req)
			})
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.for_channel(3).await.stop_download().await;
		let sent = sent.lock().unwrap().take();
		assert_eq!(sent, Some(((144, 0x6414, Some(3)), true)));
	}

	/// Shapes taken from a capture of the official app (names and channels only).
	#[test]
	fn parses_search_batch() {
		let xml = r#"<?xml version="1.0" encoding="UTF-8" ?>
<body>
<FileInfoList version="1.1">
<FileInfo>
<channelId>1</channelId>
<handle>0</handle>
<name>0220261129235958</name>
<streamType>mainStream</streamType>
<containsAudio>1</containsAudio>
<recordType>sched</recordType>
<sizeL>1214251008</sizeL>
<sizeH>0</sizeH>
<supportSub>1</supportSub>
<startTime><year>2026</year><month>11</month><day>29</day><hour>23</hour><minute>59</minute><second>58</second></startTime>
<endTime><year>2026</year><month>11</month><day>30</day><hour>0</hour><minute>37</minute><second>49</second></endTime>
</FileInfo>
<FileInfo>
<channelId>1</channelId>
<handle>0</handle>
<name>0220261130003749</name>
<streamType>subStream</streamType>
<containsAudio>0</containsAudio>
<recordType>manual ,io ,md ,sched</recordType>
<sizeL>17825792</sizeL>
<sizeH>1</sizeH>
<supportSub>1</supportSub>
<startTime><year>2026</year><month>11</month><day>30</day><hour>0</hour><minute>37</minute><second>49</second></startTime>
<endTime><year>2026</year><month>11</month><day>30</day><hour>0</hour><minute>38</minute><second>22</second></endTime>
</FileInfo>
</FileInfoList>
</body>"#;
		let x = BcXml::try_parse(xml.as_bytes()).expect("parse");
		let recs: Vec<Recording> = x
			.file_info_list
			.unwrap()
			.items
			.into_iter()
			.filter_map(recording_from)
			.collect();
		assert_eq!(recs.len(), 2);
		assert_eq!(recs[0].name, "0220261129235958");
		assert_eq!(recs[0].start, t(2026, 11, 29, 23, 59, 58));
		assert_eq!(recs[0].size, 1214251008);
		assert!(recs[0].has_audio);
		assert_eq!(recs[0].stream, StreamKind::Main);
		assert_eq!(recs[1].record_types, vec!["manual", "io", "md", "sched"]);
		assert_eq!(recs[1].size, 17825792 + (1 << 32));
		assert_eq!(recs[1].stream, StreamKind::Sub);
	}

	#[test]
	fn parses_record_days() {
		let xml = r#"<?xml version="1.0" encoding="UTF-8" ?>
<body>
<DayRecords version="1.1">
<startTime><year>2026</year><month>11</month><day>1</day><hour>0</hour><minute>0</minute><second>0</second></startTime>
<endTime><year>2026</year><month>11</month><day>30</day><hour>23</hour><minute>59</minute><second>59</second></endTime>
<DayRecordList>
<DayRecord>
<index>0</index>
<channelId>1</channelId>
<dayTypeList>
<dayType><index>15</index><type>normal</type></dayType>
<dayType><index>16</index><type>normal</type></dayType>
</dayTypeList>
</DayRecord>
</DayRecordList>
</DayRecords>
</body>"#;
		let x = BcXml::try_parse(xml.as_bytes()).expect("parse");
		let d = x.day_records.unwrap();
		let days: Vec<u32> = d.day_record_list.items[0]
			.day_type_list
			.as_ref()
			.unwrap()
			.items
			.iter()
			.map(|t| t.index)
			.collect();
		assert_eq!(days, vec![15, 16]);
	}

	#[test]
	fn requests_serialize_like_the_official_app() {
		let x = request(FileInfoRequest::Play {
			channel_id: 1,
			support_sub: 0,
			stream_type: "mainStream".into(),
			start_time: t(2026, 11, 30, 0, 37, 49),
			play_speed: 1,
		});
		let out = String::from_utf8(x.serialize(vec![]).unwrap()).unwrap();
		assert!(out.contains(
			"<FileInfoList version=\"1.1\"><FileInfo><channelId>1</channelId><supportSub>0</supportSub>\
			 <streamType>mainStream</streamType><startTime><year>2026</year><month>11</month><day>30</day>\
			 <hour>0</hour><minute>37</minute><second>49</second></startTime><playSpeed>1</playSpeed>\
			 </FileInfo></FileInfoList>"
		), "{out}");

		let x = request(FileInfoRequest::SearchStart {
			search_ai_track: 0,
			channel_id: 1,
			stream_type: "mainStream".into(),
			record_type: RECORD_TYPE_STRING.into(),
			file_record_type: FileRecordType {
				items: vec!["manual".into(), "sched".into()],
			},
			start_time: t(2026, 11, 30, 0, 0, 0),
			end_time: t(2026, 11, 30, 23, 59, 59),
		});
		let out = String::from_utf8(x.serialize(vec![]).unwrap()).unwrap();
		assert!(out.contains(
			"<FileInfo><searchAITrack>0</searchAITrack><channelId>1</channelId>\
			 <streamType>mainStream</streamType><recordType>manual, sched, io, md, people, face, \
			 vehicle, dog_cat, visitor, other, package, crossline, intrusion, loitering, legacy, \
			 loss, </recordType><fileRecordType><i>manual</i><i>sched</i></fileRecordType><startTime>"
		), "{out}");

		let seek = BcXml {
			replay_seek: Some(ReplaySeek {
				version: xml_ver(),
				channel_id: 0,
				seq: 7,
				seek_time: t(2026, 11, 30, 0, 0, 21),
			}),
			..Default::default()
		};
		let out = String::from_utf8(seek.serialize(vec![]).unwrap()).unwrap();
		assert!(out.contains(r#"<ReplaySeek version="1.1"><channelId>0</channelId><seq>7</seq><seekTime>"#));
	}

	/// Feeds payload chunks saved by `nvrlink-probe dissect --media-out` with
	/// NVRLINK_DISSECT_RAW=1 (u32 length + bytes, repeated). Captures contain private
	/// footage, so this only runs on request:
	/// `NVRLINK_RAW=…/tcp1_msg143.raw cargo test -p bairelay-neolink-core -- --ignored raw_chunks`
	#[tokio::test]
	#[ignore]
	async fn raw_chunks_parse() {
		let path = std::env::var("NVRLINK_RAW").expect("set NVRLINK_RAW");
		let d = std::fs::read(path).unwrap();
		let mut chunks = Vec::new();
		let mut i = 0;
		while i + 4 <= d.len() {
			let n = u32::from_le_bytes(d[i..i + 4].try_into().unwrap()) as usize;
			chunks.push(Ok(d[i + 4..i + 4 + n].to_vec()));
			i += 4 + n;
		}
		let n_chunks = chunks.len();
		let mut s = Box::pin(media_stream(futures::stream::iter(chunks)));
		let (mut ok, mut err) = (0, 0);
		while let Some(m) = s.next().await {
			match m {
				Ok(_) => ok += 1,
				Err(e) => {
					err += 1;
					if err < 3 {
						eprintln!("error after {ok} packets: {e}");
					}
				}
			}
		}
		eprintln!("{n_chunks} chunks → {ok} media packets, {err} errors");

		assert!(ok > 0);
	}

	#[test]
	fn finds_media_after_junk() {
		assert_eq!(find_media_start(b"\xc6\x95junk00dcH265"), Some(6));
		assert_eq!(find_media_start(b"xx05wb"), Some(2));
		assert_eq!(find_media_start(b"1001...."), Some(0));
		assert_eq!(find_media_start(b"nothing here"), None);
	}

	#[test]
	fn alarm_search_request_matches_official_app() {
		let x = BcXml {
			find_alarm_video: Some(FindAlarmVideo {
				version: xml_ver(),
				channel_id: 1,
				stream_type: Some(0),
				not_search_video: Some(0),
				start_time: Some(t(2026, 11, 30, 0, 0, 0)),
				end_time: Some(t(2026, 11, 30, 23, 59, 59)),
				alarm_type: Some(ALARM_TYPE_STRING.into()),
				event_alarm_type: Some(FileRecordType {
					items: vec!["md".into()],
				}),
				file_handle: None,
			}),
			..Default::default()
		};
		let out = String::from_utf8(x.serialize(vec![]).unwrap()).unwrap();
		assert!(out.contains(
			"<findAlarmVideo version=\"1.1\"><channelId>1</channelId><streamType>0</streamType>\
			 <notSearchVideo>0</notSearchVideo><startTime>"
		), "{out}");
		assert!(out.contains("</alarmType><eventAlarmType><i>md</i></eventAlarmType></findAlarmVideo>"));
		let h = BcXml {
			find_alarm_video: Some(FindAlarmVideo {
				version: xml_ver(),
				channel_id: 1,
				file_handle: Some(5),
				..Default::default()
			}),
			..Default::default()
		};
		let out = String::from_utf8(h.serialize(vec![]).unwrap()).unwrap();
		assert!(out.contains("<findAlarmVideo version=\"1.1\"><channelId>1</channelId><fileHandle>5</fileHandle></findAlarmVideo>"), "{out}");
		let reply = r#"<?xml version="1.0" encoding="UTF-8" ?>
<body>
<alarmVideoInfo version="1.1">
<channelId>1</channelId>
<fileHandle>5</fileHandle>
<bFinished>1</bFinished>
<alarmVideoList />
</alarmVideoInfo>
</body>"#;
		let x = BcXml::try_parse(reply.as_bytes()).unwrap();
		let info = x.alarm_video_info.unwrap();
		assert_eq!((info.file_handle, info.finished, info.list.items.len()), (5, 1, 0));

		// Shape seen on an RLN16-410 with events.
		let reply = r#"<?xml version="1.0" encoding="UTF-8" ?>
<body>
<alarmVideoInfo version="1.1">
<channelId>1</channelId>
<fileHandle>18</fileHandle>
<bFinished>0</bFinished>
<alarmVideoList>
<alarmVideo>
<fileName>0220261129125958</fileName>
<alarmType>people</alarmType>
<fileId></fileId>
<startTime><year>2026</year><month>11</month><day>29</day><hour>13</hour><minute>30</minute><second>56</second></startTime>
<endTime><year>2026</year><month>11</month><day>29</day><hour>13</hour><minute>31</minute><second>8</second></endTime>
</alarmVideo>
</alarmVideoList>
</alarmVideoInfo>
</body>"#;
		let info = BcXml::try_parse(reply.as_bytes()).unwrap().alarm_video_info.unwrap();
		assert_eq!(info.finished, 0);
		let e = &info.list.items[0];
		assert_eq!(e.alarm_type.as_deref(), Some("people"));
		assert_eq!(e.start_time, Some(t(2026, 11, 29, 13, 30, 56)));
		assert_eq!(e.file_name.as_deref(), Some("0220261129125958"));
	}

	#[test]
	fn time_ordering() {
		assert!(t(2026, 11, 29, 23, 59, 59) < t(2026, 11, 30, 0, 0, 0));
		assert!(t(2026, 11, 30, 0, 0, 1) > t(2026, 11, 30, 0, 0, 0));
	}
}
