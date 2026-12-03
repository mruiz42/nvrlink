use super::{connection::BcSubscription, BcCamera, Error, Result};
use crate::{bc::model::*, bc::xml::*, bcmedia::model::*};
use crossbeam_channel::Receiver;
use std::time::{Duration, Instant};

impl BcCamera {
	///
	/// Finish Talk
	///
	/// The send the talk finish to the camera.
	///
	/// It is also sent when the request for talk config returns status code 422
	///
	pub async fn talk_stop(&self) -> Result<()> {
		// Two-way audio gates on the `two_way_audio` ability — battery
		// Argus cameras don't have it. The talk path is deferred per
		// spec §10 today; gating it here is a no-cost MissingAbility
		// shape for any future bairelay caller plus the live neolink
		// CLI.
		self.has_ability_rw("two_way_audio").await?;
		let connection = self.get_connection();

		let msg_num = self.new_message_num();
		let mut sub = connection.subscribe(MSG_ID_TALKRESET, msg_num).await?;

		let msg = Bc {
			meta: BcMeta {
				msg_id: MSG_ID_TALKRESET,
				channel_id: self.channel_id,
				msg_num,
				stream_type: 0,
				response_code: 0,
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

		sub.send(msg).await?;
		let msg = sub.recv().await?;

		if let BcMeta {
			response_code: 200, ..
		} = msg.meta
		{
		} else {
			return Err(Error::UnintelligibleReply {
				reply: std::sync::Arc::new(msg),
				why: "The camera did not accept the talk stop command.",
			});
		}

		Ok(())
	}

	///
	/// Requests the [`TalkAbility`] xml
	///
	pub async fn talk_ability(&self) -> Result<TalkAbility> {
		// Same gate as the active talk methods — querying TalkAbility
		// on a non-talk camera should surface MissingAbility, not the
		// generic protocol error the camera replies with.
		self.has_ability_ro("two_way_audio").await?;
		let connection = self.get_connection();
		let msg_num = self.new_message_num();
		let mut sub_get = connection.subscribe(MSG_ID_TALKABILITY, msg_num).await?;
		let get = Bc {
			meta: BcMeta {
				msg_id: MSG_ID_TALKABILITY,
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

		if let BcBody::ModernMsg(ModernMsg {
			payload:
				Some(BcPayloads::BcXml(BcXml {
					talk_ability: Some(talk_ability),
					..
				})),
			..
		}) = msg.body
		{
			Ok(talk_ability)
		} else {
			Err(Error::UnintelligibleReply {
				reply: std::sync::Arc::new(msg),
				why: "Expected TalkAbility xml but it was not received",
			})
		}
	}

	///
	/// Send sound to the camera
	///
	/// The data should be in the format as described in `<TalkAbility>` xml
	/// This method assumes that you have set up the data in the desired format
	/// in the `<TalkAbility>` xml
	///
	/// It also checks that it is ADPCM as the code is written to accept only that
	///
	/// Four blocks go out per message, paced to real time with a short lead
	/// ([`TALK_LEAD`]) so the speaker's buffer doesn't run dry. The device's
	/// replies are read (and dropped) while waiting, so they never pile up in
	/// the connection.
	///
	/// # Parameters
	///
	/// * `adpcm` - Data must be adpcm in DVI-4 format
	///
	/// * `talk_config` - The talk config that describes the adpcm data
	///
	///
	pub async fn talk(&self, adpcm: &[u8], talk_config: TalkConfig) -> Result<()> {
		self.has_ability_rw("two_way_audio").await?;
		let (full_block_size, sample_rate) = talk_format(&talk_config)?;
		self.start_talk(talk_config).await?;

		if let Err(e) = self.send_buffered(adpcm, full_block_size, sample_rate).await {
			// As in the streaming path: don't leave the speaker reserved.
			let _ = self.talk_stop().await;
			return Err(e);
		}
		self.talk_stop().await?;

		Ok(())
	}

	/// Send `adpcm` for [`BcCamera::talk`], paced, and wait for it to play out.
	async fn send_buffered(
		&self,
		adpcm: &[u8],
		full_block_size: usize,
		sample_rate: u16,
	) -> Result<()> {
		let connection = self.get_connection();
		let msg_num = self.new_message_num();
		let mut sub = connection.subscribe(MSG_ID_TALK, msg_num).await?;

		const BLOCK_PER_PAYLOAD: usize = 4;

		let start = Instant::now();
		let mut queued = Duration::ZERO;
		for payload_bytes in adpcm.chunks(full_block_size * BLOCK_PER_PAYLOAD) {
			let blocks: Vec<&[u8]> = payload_bytes
				.chunks(full_block_size)
				.filter(|b| b.len() > BLOCK_HEADER_SIZE)
				.collect();
			if blocks.is_empty() {
				continue;
			}
			sub.send(self.talk_msg(msg_num, &blocks)?).await?;
			queued += play_time(blocks.iter().map(|b| b.len()), sample_rate);
			drain_until(&mut sub, start + queued.saturating_sub(TALK_LEAD)).await;
		}

		// Talk reset drops whatever the speaker still holds: let it play out first.
		drain_until(&mut sub, start + queued + PLAYOUT_MARGIN).await;
		Ok(())
	}

	///
	/// Send sound to the camera through a channel
	///
	/// This is similar to [`talk`] except it uses a channel to receive data
	///
	/// The data should be in the format as described in `<TalkAbility>` xml
	/// This method assumes that you have set up the data in the desired format
	/// in the `<TalkAbility>` xml
	///
	/// It also checks that it is ADPCM as the code is written to accept only that
	///
	/// The channel is read on a thread of its own, so waiting for input never
	/// parks a tokio worker. See [`BcCamera::talk_stream_async`] for the rest.
	///
	/// # Parameters
	///
	/// * `adpcm` - Data must be adpcm in DVI-4 format
	///
	/// * `talk_config` - The talk config that describes the adpcm data
	///
	///
	pub async fn talk_stream(&self, rx: Receiver<Vec<u8>>, talk_config: TalkConfig) -> Result<()> {
		let (tx, async_rx) = tokio::sync::mpsc::channel(8);
		// Ends when the input closes, or when the talk is over (the send fails).
		std::thread::Builder::new()
			.name("talk-input".into())
			.spawn(move || {
				while let Ok(data) = rx.recv() {
					if tx.blocking_send(data).is_err() {
						break;
					}
				}
			})
			.map_err(|_| Error::Other("could not start the talk input thread"))?;
		self.talk_stream_async(async_rx, talk_config).await
	}

	///
	/// Send sound to the camera as it arrives on an async channel
	///
	/// Bytes are cut into blocks of `lengthPerEncoder / 2 + 4` bytes (the
	/// ADPCM header and its samples), one block per message, however the
	/// input is chunked. Each block waits for the device's reply (at most
	/// [`TALK_ACK_TIMEOUT`]). When the channel closes, a last short block is
	/// sent if it holds any samples, then the talk is stopped once the
	/// speaker has played what it was sent.
	///
	/// On an error after the talk has started, a talk stop is still tried, so
	/// the speaker isn't left reserved.
	///
	/// # Parameters
	///
	/// * `rx` - ADPCM blocks in DVI-4 format, in the format of `talk_config`
	///
	/// * `talk_config` - The talk config that describes the adpcm data
	///
	pub async fn talk_stream_async(
		&self,
		rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
		talk_config: TalkConfig,
	) -> Result<()> {
		self.talk_stream_async_if(rx, talk_config, || true).await
	}

	///
	/// [`BcCamera::talk_stream_async`], sending only if `still_wanted` says so
	/// once the camera has accepted the talk config
	///
	/// A push-to-talk control can be let go while the talk is still being set
	/// up (the TalkConfig round trip, a 422 takeover). Then nothing that was
	/// queued may go out: the talk is stopped again and `Ok` returned without
	/// sending a block. Once it has started, the blocks queued in `rx` are
	/// sent as usual.
	///
	pub async fn talk_stream_async_if(
		&self,
		rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
		talk_config: TalkConfig,
		still_wanted: impl FnOnce() -> bool,
	) -> Result<()> {
		self.has_ability_rw("two_way_audio").await?;
		let (full_block_size, sample_rate) = talk_format(&talk_config)?;
		self.start_talk(talk_config).await?;
		if !still_wanted() {
			drop(rx);
			return self.talk_stop().await;
		}

		let playing_until = match self.stream_blocks(rx, full_block_size, sample_rate).await {
			Ok(until) => until,
			Err(e) => {
				let _ = self.talk_stop().await;
				return Err(e);
			}
		};
		// Talk reset drops whatever the speaker still holds: let it play out first.
		tokio::time::sleep_until((playing_until + PLAYOUT_MARGIN).into()).await;
		self.talk_stop().await?;

		Ok(())
	}

	/// Send the blocks from `rx`, one per message, each acknowledged. Returns
	/// when the speaker is expected to have played everything.
	async fn stream_blocks(
		&self,
		mut rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
		full_block_size: usize,
		sample_rate: u16,
	) -> Result<Instant> {
		let connection = self.get_connection();
		let msg_num = self.new_message_num();
		let mut sub = connection.subscribe(MSG_ID_TALK, msg_num).await?;

		let mut pending: Vec<u8> = Vec::new();
		let mut open = true;
		let mut playing_until = Instant::now();
		loop {
			while open && pending.len() < full_block_size {
				match rx.recv().await {
					Some(data) => pending.extend(data),
					None => open = false,
				}
			}
			let take = pending.len().min(full_block_size);
			if take <= BLOCK_HEADER_SIZE {
				// The input closed; a header alone has nothing to play.
				break;
			}
			let block: Vec<u8> = pending.drain(..take).collect();
			sub.send(self.talk_msg(msg_num, &[&block])?).await?;
			// The speaker plays blocks back to back from when the first arrived (or
			// from now, if it ran dry meanwhile).
			playing_until =
				playing_until.max(Instant::now()) + play_time([block.len()], sample_rate);
			tokio::time::timeout(TALK_ACK_TIMEOUT, sub.recv()).await??;
		}
		Ok(playing_until)
	}

	/// Send TalkConfig (msg 201) and wait for the camera to accept it.
	///
	/// If another client is already talking OR if we crashed before sending
	/// msgid 11 the camera will reply 422: the speaker is taken over with a
	/// talk stop and the original request is sent again.
	async fn start_talk(&self, talk_config: TalkConfig) -> Result<()> {
		let connection = self.get_connection();
		let msg_num = self.new_message_num();
		let mut sub = connection.subscribe(MSG_ID_TALKCONFIG, msg_num).await?;

		let build_talk_config_msg = |talk_config: TalkConfig| Bc {
			meta: BcMeta {
				msg_id: MSG_ID_TALKCONFIG,
				channel_id: self.channel_id,
				msg_num,
				stream_type: 0,
				response_code: 0,
				class: 0x6414,
			},
			body: BcBody::ModernMsg(ModernMsg {
				extension: Some(Extension {
					channel_id: Some(self.channel_id),
					..Default::default()
				}),
				payload: Some(BcPayloads::BcXml(BcXml {
					talk_config: Some(talk_config),
					..Default::default()
				})),
			}),
		};

		sub.send(build_talk_config_msg(talk_config.clone())).await?;
		let mut msg = sub.recv().await?;

		// The official client retries the original TalkConfig request —
		// re-send the request, NOT the 422 reply.
		if let BcMeta {
			response_code: 422, ..
		} = msg.meta
		{
			self.talk_stop().await?;
			sub.send(build_talk_config_msg(talk_config)).await?;
			msg = sub.recv().await?;
		}

		if let BcMeta {
			response_code: 200, ..
		} = msg.meta
		{
			Ok(())
		} else {
			Err(Error::UnintelligibleReply {
				reply: std::sync::Arc::new(msg),
				why:
					"The camera did not accept the TalkConfig xml. Audio format is likely incorrect",
			})
		}
	}

	/// One talk message (msg 202) carrying `blocks`, each in its own `01wb` frame.
	fn talk_msg(&self, msg_num: u16, blocks: &[&[u8]]) -> Result<Bc> {
		let mut payload = vec![];
		for block in blocks {
			let bcmedia_adpcm = BcMedia::Adpcm(BcMediaAdpcm {
				data: block.to_vec(),
			});
			payload = bcmedia_adpcm.serialize(payload)?;
		}
		Ok(Bc {
			meta: BcMeta {
				msg_id: MSG_ID_TALK,
				channel_id: self.channel_id,
				msg_num,
				stream_type: 0,
				response_code: 0,
				class: 0x6414,
			},
			body: BcBody::ModernMsg(ModernMsg {
				extension: Some(Extension {
					channel_id: Some(self.channel_id),
					binary_data: Some(1),
					..Default::default()
				}),
				payload: Some(BcPayloads::Binary(payload)),
			}),
		})
	}
}

/// Bytes of the ADPCM block header (predictor i16, step index, a reserved byte).
const BLOCK_HEADER_SIZE: usize = 4;

/// How far ahead of real time [`BcCamera::talk`] keeps the speaker's buffer.
pub const TALK_LEAD: Duration = Duration::from_millis(250);

/// Extra wait after the expected end of playback, before the talk stop.
const PLAYOUT_MARGIN: Duration = Duration::from_millis(100);

/// How long [`BcCamera::talk_stream_async`] waits for the device to
/// acknowledge a block before giving up.
pub const TALK_ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// The block size (header included) and sample rate `talk_config` asks for.
/// Errors before any traffic when it isn't ADPCM, or is unusable.
fn talk_format(talk_config: &TalkConfig) -> Result<(usize, u16)> {
	let audio = &talk_config.audio_config;
	if audio.audio_type != "adpcm" {
		return Err(Error::UnknownTalkEncoding);
	}
	let block_size = usize::from(audio.length_per_encoder / 2);
	if block_size == 0 || audio.sample_rate == 0 {
		return Err(Error::Other(
			"the talk config has no block size or sample rate",
		));
	}
	Ok((block_size + BLOCK_HEADER_SIZE, audio.sample_rate))
}

/// How long the speaker takes to play blocks of these lengths (header
/// included). Each block holds two samples per byte after its header; the
/// header is the predictor, not a played sample (RFC 3551 DVI4). A block too
/// short for its header plays nothing.
fn play_time(block_lens: impl IntoIterator<Item = usize>, sample_rate: u16) -> Duration {
	const SAMPLES_PER_BYTE: usize = 2;
	if sample_rate == 0 {
		return Duration::ZERO;
	}
	let samples: usize = block_lens
		.into_iter()
		.map(|len| len.saturating_sub(BLOCK_HEADER_SIZE) * SAMPLES_PER_BYTE)
		.sum();
	Duration::from_secs_f64(samples as f64 / f64::from(sample_rate))
}

/// Wait until `until`, reading (and dropping) the device's replies meanwhile:
/// unread, they would fill the subscription and stall the connection.
async fn drain_until(sub: &mut BcSubscription<'_>, until: Instant) {
	let until = tokio::time::Instant::from(until);
	loop {
		tokio::select! {
			_ = tokio::time::sleep_until(until) => return,
			reply = sub.recv() => {
				if reply.is_err() {
					// The subscription is gone: nothing left to drain.
					tokio::time::sleep_until(until).await;
					return;
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::bc_protocol::connection::mock::{reply_200_empty, reply_err_code, MockConnection};

	fn ok_talk_config() -> TalkConfig {
		TalkConfig {
			version: "1.1".to_string(),
			channel_id: 0,
			duplex: "FDX".to_string(),
			audio_stream_mode: "followVideoStream".to_string(),
			audio_config: AudioConfig {
				priority: None,
				audio_type: "adpcm".to_string(),
				sample_rate: 16000,
				sample_precision: 16,
				length_per_encoder: 1024,
				sound_track: "mono".to_string(),
			},
		}
	}

	fn bad_talk_config() -> TalkConfig {
		let mut t = ok_talk_config();
		t.audio_config.audio_type = "aac".to_string();
		t
	}

	// ── talk_stop ─────────────────────────────────────────────────────

	#[tokio::test]
	async fn talk_stop_happy_path_accepts_200() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKRESET)
			.reply_with(reply_200_empty)
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;
		cam.talk_stop().await.expect("talk_stop 200");
	}

	#[tokio::test]
	async fn talk_stop_non_200_returns_unintelligible() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKRESET)
			.reply_with(|req| reply_err_code(req, 500))
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;
		let err = cam.talk_stop().await.expect_err("should fail");
		assert!(matches!(err, Error::UnintelligibleReply { .. }));
	}

	// ── talk_ability ──────────────────────────────────────────────────

	#[tokio::test]
	async fn talk_ability_happy_path_parses_xml() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKABILITY)
			.reply_with(|req| {
				Bc::new_from_xml(
					BcMeta {
						msg_id: MSG_ID_TALKABILITY,
						channel_id: req.meta.channel_id,
						msg_num: req.meta.msg_num,
						stream_type: 0,
						response_code: 200,
						class: 0x6414,
					},
					BcXml {
						talk_ability: Some(TalkAbility {
							version: "1.1".to_string(),
							duplex_list: vec![DuplexList {
								duplex: "FDX".to_string(),
							}],
							audio_stream_mode_list: vec![AudioStreamModeList {
								audio_stream_mode: "followVideoStream".to_string(),
							}],
							audio_config_list: vec![AudioConfigList {
								audio_config: ok_talk_config().audio_config,
							}],
						}),
						..Default::default()
					},
				)
			})
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;
		let ability = cam.talk_ability().await.expect("ability");
		assert_eq!(ability.version, "1.1");
		assert_eq!(ability.duplex_list.len(), 1);
		assert_eq!(ability.audio_config_list.len(), 1);
	}

	#[tokio::test]
	async fn talk_ability_missing_xml_returns_unintelligible() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKABILITY)
			.reply_with(reply_200_empty)
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;
		let err = cam.talk_ability().await.expect_err("should fail");
		assert!(matches!(err, Error::UnintelligibleReply { .. }));
	}

	// ── talk: input validation ────────────────────────────────────────

	#[tokio::test]
	async fn talk_rejects_non_adpcm_audio_type_before_network() {
		// Non-adpcm config must short-circuit before any reply is
		// scripted; we script nothing to prove no traffic occurs.
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKCONFIG)
			.reply_none()
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;
		let err = cam
			.talk(&[0u8; 16], bad_talk_config())
			.await
			.expect_err("should fail");
		assert!(matches!(err, Error::UnknownTalkEncoding));
	}

	#[tokio::test]
	async fn talk_stream_rejects_non_adpcm_audio_type_before_network() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKCONFIG)
			.reply_none()
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;
		let (_tx, rx) = crossbeam_channel::unbounded::<Vec<u8>>();
		let err = cam
			.talk_stream(rx, bad_talk_config())
			.await
			.expect_err("should fail");
		assert!(matches!(err, Error::UnknownTalkEncoding));
	}

	// ── talk: non-200 on TalkConfig reply ─────────────────────────────

	#[tokio::test]
	async fn talk_non_200_on_talkconfig_returns_unintelligible() {
		// TalkConfig reply returns 500 directly (not 422, so no retry).
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKCONFIG)
			.reply_with(|req| reply_err_code(req, 500))
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;
		let r = tokio::time::timeout(
			Duration::from_millis(300),
			cam.talk(&[0u8; 16], ok_talk_config()),
		)
		.await;
		let err = r.expect("timely").expect_err("should fail");
		assert!(matches!(err, Error::UnintelligibleReply { .. }));
	}

	// ── talk: happy path (TALKCONFIG 200 → TALK block → TALKRESET) ────

	#[tokio::test]
	async fn talk_happy_path_sends_config_block_and_stop() {
		// Use tiny adpcm buffer (16 bytes) so only one TALK payload
		// fires and std::thread::sleep stays well under 100 ms.
		let mut cfg = ok_talk_config();
		cfg.audio_config.length_per_encoder = 8; // block_size = 4
		cfg.audio_config.sample_rate = 16000;

		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKCONFIG)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_TALK)
			.reply_none()
			.expect_msg(MSG_ID_TALKRESET)
			.reply_with(reply_200_empty)
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;
		let adpcm = vec![0u8; 32]; // 4 blocks of 8 bytes = 1 payload
		tokio::time::timeout(Duration::from_secs(2), cam.talk(&adpcm, cfg))
			.await
			.expect("no hang")
			.expect("talk ok");
	}

	#[tokio::test]
	async fn talk_retries_once_on_422_config_reply() {
		// First TALKCONFIG → 422, which triggers an internal talk_stop
		// (TALKRESET → 200) and a retry (TALKCONFIG → 200).
		let mut cfg = ok_talk_config();
		cfg.audio_config.length_per_encoder = 8;
		cfg.audio_config.sample_rate = 16000;

		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKCONFIG)
			.reply_with(|req| reply_err_code(req, 422))
			.expect_msg(MSG_ID_TALKRESET)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_TALKCONFIG)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_TALK)
			.reply_none()
			.expect_msg(MSG_ID_TALKRESET)
			.reply_with(reply_200_empty)
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;
		let adpcm = vec![0u8; 32];
		tokio::time::timeout(Duration::from_secs(2), cam.talk(&adpcm, cfg))
			.await
			.expect("no hang")
			.expect("retry ok");
	}

	// ── talk_stream: happy path through ADPCM block loop ─────────────

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn talk_stream_happy_path_streams_one_block_then_closes_channel() {
		let mut cfg = ok_talk_config();
		cfg.audio_config.length_per_encoder = 8; // full_block_size = 8 bytes
		cfg.audio_config.sample_rate = 16000;

		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKCONFIG)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_TALK)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_TALKRESET)
			.reply_with(reply_200_empty)
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;

		let (tx, rx) = crossbeam_channel::unbounded::<Vec<u8>>();
		// Push exactly one full block (8 bytes), then close.
		tx.send(vec![0x10, 0x20, 0x30, 0x40, 0x55, 0x66, 0x77, 0x88])
			.unwrap();
		drop(tx);

		let r = tokio::time::timeout(Duration::from_secs(2), cam.talk_stream(rx, cfg)).await;
		r.expect("no hang").expect("talk_stream ok");
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn talk_stream_422_retry_on_talkconfig_then_streams() {
		let mut cfg = ok_talk_config();
		cfg.audio_config.length_per_encoder = 8;
		cfg.audio_config.sample_rate = 16000;

		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKCONFIG)
			.reply_with(|req| reply_err_code(req, 422))
			.expect_msg(MSG_ID_TALKRESET)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_TALKCONFIG)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_TALK)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_TALKRESET)
			.reply_with(reply_200_empty)
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;

		let (tx, rx) = crossbeam_channel::unbounded::<Vec<u8>>();
		tx.send(vec![1u8, 2, 3, 4, 5, 6, 7, 8]).unwrap();
		drop(tx);

		let r = tokio::time::timeout(Duration::from_secs(2), cam.talk_stream(rx, cfg)).await;
		r.expect("no hang").expect("retry ok");
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn talk_stream_non_200_on_config_returns_unintelligible() {
		let mut cfg = ok_talk_config();
		cfg.audio_config.length_per_encoder = 8;
		cfg.audio_config.sample_rate = 16000;

		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKCONFIG)
			.reply_with(|req| reply_err_code(req, 500))
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;
		let (_tx, rx) = crossbeam_channel::unbounded::<Vec<u8>>();

		let r = tokio::time::timeout(Duration::from_millis(500), cam.talk_stream(rx, cfg)).await;
		let err = r.expect("timely").expect_err("should fail");
		assert!(matches!(err, Error::UnintelligibleReply { .. }));
	}

	// ── pacing ────────────────────────────────────────────────────────

	#[test]
	fn play_time_counts_the_samples_of_each_block_sent() {
		// 516-byte blocks: 512 bytes of samples = 1024 samples = 64 ms at 16 kHz.
		assert_eq!(play_time([516], 16000), Duration::from_millis(64));
		assert_eq!(play_time([516; 4], 16000), Duration::from_millis(256));
		// A short final chunk: 1 full block and one of 2 sample bytes (4 samples).
		assert_eq!(
			play_time([516, 6], 16000),
			Duration::from_secs_f64(1028.0 / 16000.0)
		);
		// Blocks too short for their header play nothing, and never underflow.
		assert_eq!(play_time([4, 3, 0], 16000), Duration::ZERO);
		assert_eq!(play_time([], 16000), Duration::ZERO);
		assert_eq!(play_time([516], 0), Duration::ZERO);
	}

	#[test]
	fn talk_format_rejects_unusable_configs() {
		assert_eq!(talk_format(&ok_talk_config()).unwrap(), (516, 16000));
		assert!(matches!(
			talk_format(&bad_talk_config()),
			Err(Error::UnknownTalkEncoding)
		));
		let mut cfg = ok_talk_config();
		cfg.audio_config.sample_rate = 0;
		assert!(talk_format(&cfg).is_err());
		let mut cfg = ok_talk_config();
		cfg.audio_config.length_per_encoder = 1;
		assert!(talk_format(&cfg).is_err());
	}

	#[tokio::test]
	async fn talk_with_a_short_final_chunk_does_not_underflow() {
		// 10 bytes with 8-byte blocks: one full block, then 2 stray bytes (shorter
		// than a header) that are dropped. The old pacing subtracted 16 from 10.
		let mut cfg = ok_talk_config();
		cfg.audio_config.length_per_encoder = 8;

		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKCONFIG)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_TALK)
			.reply_none()
			.expect_msg(MSG_ID_TALKRESET)
			.reply_with(reply_200_empty)
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;
		tokio::time::timeout(Duration::from_secs(2), cam.talk(&[0u8; 10], cfg))
			.await
			.expect("no hang")
			.expect("talk ok");
	}

	#[tokio::test]
	async fn talk_with_only_a_partial_header_sends_no_audio() {
		let mut cfg = ok_talk_config();
		cfg.audio_config.length_per_encoder = 8;

		// No TALK expected: a second message would be checked against TALKRESET.
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKCONFIG)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_TALKRESET)
			.reply_with(reply_200_empty)
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;
		tokio::time::timeout(Duration::from_secs(2), cam.talk(&[0u8; 3], cfg))
			.await
			.expect("no hang")
			.expect("talk ok");
	}

	/// A TALK reply that also records the ADPCM block data the message carried.
	fn record_blocks(
		seen: &std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
	) -> impl FnOnce(&Bc) -> Bc + Send + Sync + 'static {
		let seen = seen.clone();
		move |req| {
			if let BcBody::ModernMsg(ModernMsg {
				payload: Some(BcPayloads::Binary(data)),
				..
			}) = &req.body
			{
				let mut buf = bytes::BytesMut::from(data.as_slice());
				while !buf.is_empty() {
					match BcMedia::deserialize(&mut buf).expect("our own framing") {
						BcMedia::Adpcm(a) => seen.lock().unwrap().push(a.data),
						other => panic!("expected Adpcm, got {other:?}"),
					}
				}
			}
			reply_200_empty(req)
		}
	}

	#[tokio::test]
	async fn talk_stream_async_cuts_input_into_blocks_and_sends_the_tail() {
		let mut cfg = ok_talk_config();
		cfg.audio_config.length_per_encoder = 8; // 8-byte blocks

		let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKCONFIG)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_TALK)
			.reply_with(record_blocks(&seen))
			.expect_msg(MSG_ID_TALK)
			.reply_with(record_blocks(&seen))
			.expect_msg(MSG_ID_TALKRESET)
			.reply_with(reply_200_empty)
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;

		// 13 bytes in odd pieces: one 8-byte block, then a 5-byte tail (a header and
		// one byte of samples).
		let (tx, rx) = tokio::sync::mpsc::channel(8);
		for piece in [vec![1u8, 2, 3], vec![4, 5, 6], vec![7, 8, 9, 10], vec![11, 12, 13]] {
			tx.send(piece).await.unwrap();
		}
		drop(tx);

		tokio::time::timeout(Duration::from_secs(2), cam.talk_stream_async(rx, cfg))
			.await
			.expect("no hang")
			.expect("talk ok");
		assert_eq!(
			*seen.lock().unwrap(),
			vec![vec![1u8, 2, 3, 4, 5, 6, 7, 8], vec![9, 10, 11, 12, 13]]
		);
	}

	#[tokio::test]
	async fn talk_stream_async_drops_a_header_only_tail() {
		let mut cfg = ok_talk_config();
		cfg.audio_config.length_per_encoder = 8;

		let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKCONFIG)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_TALK)
			.reply_with(record_blocks(&seen))
			.expect_msg(MSG_ID_TALKRESET)
			.reply_with(reply_200_empty)
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;

		let (tx, rx) = tokio::sync::mpsc::channel(8);
		tx.send(vec![0u8; 12]).await.unwrap(); // a block, then 4 bytes: a header alone
		drop(tx);

		tokio::time::timeout(Duration::from_secs(2), cam.talk_stream_async(rx, cfg))
			.await
			.expect("no hang")
			.expect("talk ok");
		assert_eq!(seen.lock().unwrap().len(), 1);
	}

	#[tokio::test]
	async fn talk_stream_async_if_sends_nothing_when_let_go_during_set_up() {
		// Audio queued while the talk was being set up, but the control was let go
		// before the camera accepted the config: only the config and a stop go out.
		// A TALK message would not match the next expectation and fail the test.
		let mut cfg = ok_talk_config();
		cfg.audio_config.length_per_encoder = 8;

		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKCONFIG)
			.reply_with(reply_200_empty)
			.expect_msg(MSG_ID_TALKRESET)
			.reply_with(reply_200_empty)
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;

		let (tx, rx) = tokio::sync::mpsc::channel(8);
		tx.send(vec![0u8; 8]).await.unwrap();
		tokio::time::timeout(
			Duration::from_secs(2),
			cam.talk_stream_async_if(rx, cfg, || false),
		)
		.await
		.expect("no hang")
		.expect("talk ok");
		assert!(tx.is_closed(), "the queued audio was dropped");
	}

	#[tokio::test]
	async fn talk_stream_waits_for_input_without_blocking_the_runtime() {
		// A current-thread runtime: if waiting for input blocked the thread, the
		// timer below could never fire and this test would hang.
		let mut cfg = ok_talk_config();
		cfg.audio_config.length_per_encoder = 8;

		let mock = MockConnection::new()
			.expect_msg(MSG_ID_TALKCONFIG)
			.reply_with(reply_200_empty)
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("two_way_audio", true).await;

		let (_tx, rx) = crossbeam_channel::unbounded::<Vec<u8>>();
		let r = tokio::time::timeout(Duration::from_millis(200), cam.talk_stream(rx, cfg)).await;
		assert!(r.is_err(), "still waiting for input, as it should");
	}

	/// Each public talk method gates on the `two_way_audio` ability;
	/// a fresh camera with no abilities populated must surface the
	/// gate as `MissingAbility` (CLI exit code 6) rather than the
	/// generic protocol error a non-talk camera would otherwise
	/// reply with.
	#[tokio::test]
	async fn talk_methods_gate_on_two_way_audio_ability() {
		// All four entrypoints share the same gate.
		let mock = MockConnection::new().build().await;
		let cam = BcCamera::from_mock_connection(mock).await;
		assert!(matches!(
			cam.talk_stop().await.unwrap_err(),
			Error::MissingAbility { .. }
		));
		assert!(matches!(
			cam.talk_ability().await.unwrap_err(),
			Error::MissingAbility { .. }
		));
		// `talk` and `talk_stream` need TalkConfig args; a default-shaped
		// one suffices because we never reach the body — the gate fires
		// first.
		let cfg = TalkConfig::default();
		assert!(matches!(
			cam.talk(&[], cfg.clone()).await.unwrap_err(),
			Error::MissingAbility { .. }
		));
		let (_tx, rx) = crossbeam_channel::unbounded::<Vec<u8>>();
		assert!(matches!(
			cam.talk_stream(rx, cfg).await.unwrap_err(),
			Error::MissingAbility { .. }
		));
	}
}
