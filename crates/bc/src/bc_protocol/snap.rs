// use futures::{StreamExt, TryStreamExt};

use super::{
	connection::{BcConnection, BcSubscription},
	BcCamera, Error, Result,
};
use crate::bc::{model::*, xml::*};

#[cfg(test)]
use crate::bc_protocol::connection::mock::{reply_err_code, MockConnection};

/// How long one snapshot may take once it is the connection's only one.
/// A chunk lost in the dispatcher (#18) would otherwise leave it waiting
/// forever; a real picture takes well under a second.
const SNAPSHOT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

impl BcCamera {
	/// Get the snapshot image (a JPEG).
	///
	/// Snapshots on one connection run one at a time (their chunks share
	/// a msg-id wildcard); a caller waits for the one before it.
	///
	/// # Errors
	/// `MissingAbility` without the preview ability; `Timeout` if the
	/// picture isn't complete within [`SNAPSHOT_TIMEOUT`] of its turn;
	/// `CameraServiceUnavailable` / `UnintelligibleReply` for a refused,
	/// malformed, oversized or truncated reply.
	pub async fn get_snapshot(&self) -> Result<Vec<u8>> {
		// Gate on the `preview` ability — every Reolink camera that
		// produces a snapshot also advertises preview (the snap path
		// pulls a JPEG out of the same imager pipeline). Without this
		// gate, a `MissingAbility` outcome surfaces as the generic
		// `CameraServiceUnavailable` and the CLI exit code maps to 5
		// (protocol) instead of the more accurate 6 (unsupported).
		self.has_ability_ro("preview").await?;
		// The wait for the lock isn't timed: the holder's own timeout
		// bounds it.
		let _one_at_a_time = self.snap_lock.lock().await;
		tokio::time::timeout(SNAPSHOT_TIMEOUT, self.snapshot_transfer())
			.await
			.unwrap_or_else(|elapsed| {
				log::warn!(
					"Snapshot on channel {}: no complete picture within {:?}",
					self.channel_id,
					SNAPSHOT_TIMEOUT
				);
				Err(elapsed.into())
			})
	}

	/// The request and the picture's chunks, untimed (see `get_snapshot`).
	async fn snapshot_transfer(&self) -> Result<Vec<u8>> {
		let connection = self.get_connection();
		let msg_num = self.new_message_num();
		let mut sub_get = connection.subscribe(MSG_ID_SNAP, msg_num).await?;
		// #15: the wildcard for the binary chunks must exist before the
		// request goes out. The recorder sends the first chunks right
		// behind the XML reply; installing the wildcard afterwards lost
		// chunks that arrived on a new msg_num before it was registered.
		let chunk_sub = connection.subscribe_to_id(MSG_ID_SNAP).await?;
		let get = Bc {
			meta: BcMeta {
				msg_id: MSG_ID_SNAP,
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
					snap: Some(Snap {
						version: "1.1".to_string(),
						channel_id: self.channel_id,
						logic_channel: Some(self.channel_id),
						time: 0,
						full_frame: Some(0),
						stream_type: Some("main".to_string()),
						..Default::default()
					}),
					..Default::default()
				})),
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
			payload:
				Some(BcPayloads::BcXml(BcXml {
					snap:
						Some(Snap {
							file_name: Some(filename),
							picture_size: Some(expected_size),
							..
						}),
					..
				})),
			..
		}) = msg.body
		{
			log::trace!("Got snap XML {} with size {}", filename, expected_size);
			// The binary chunks follow on ID 109, either on the request's
			// msg_num (they land in `sub_get`) or on a new one (the
			// wildcard `chunk_sub`); `SnapChunks` reads whichever
			// delivers first. `sub_get` stays open: dropping it would
			// discard chunks already queued in it.
			//
			// Hard cap on the snapshot size: the loop below appends every
			// 200-coded chunk to `result` and only terminates on a non-200
			// response_code or connection drop. Without this cap, a buggy
			// or malicious camera reply can OOM the process. 16 MiB is
			// well above any 4K JPEG observed on Argus hardware.
			const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;
			if (expected_size as usize) > MAX_SNAPSHOT_BYTES {
				return Err(Error::CameraServiceUnavailable {
					id: MSG_ID_SNAP,
					code: 200,
				});
			}
			let mut chunks = SnapChunks::new(&connection, sub_get, chunk_sub);
			let expected_size = expected_size as usize;

			let mut result: Vec<u8> = Vec::with_capacity(expected_size);
			log::trace!("Waiting for packets on {}", msg_num);
			let mut msg = chunks.next().await?;

			while msg.meta.response_code == 200 {
				// sends 200 while more is to come
				//       201 when finished

				if let BcBody::ModernMsg(ModernMsg {
					extension: Some(Extension {
						binary_data: Some(1),
						..
					}),
					payload: Some(BcPayloads::Binary(data)),
				}) = msg.body
				{
					result.extend_from_slice(&data);
					if result.len() > MAX_SNAPSHOT_BYTES {
						return Err(Error::CameraServiceUnavailable {
							id: MSG_ID_SNAP,
							code: 200,
						});
					}
				} else {
					return Err(Error::UnintelligibleReply {
						reply: std::sync::Arc::new(msg),
						why: "Expected binary data but got something else",
					});
				}
				log::trace!(
					"Got packet size is now {} of {}",
					result.len(),
					expected_size
				);
				msg = chunks.next().await?;
			}

			if msg.meta.response_code == 201 {
				// 201 means all binary data sent
				if let BcBody::ModernMsg(ModernMsg {
					extension: Some(Extension {
						binary_data: Some(1),
						..
					}),
					payload,
				}) = msg.body
				{
					if let Some(BcPayloads::Binary(data)) = payload {
						// Add last data if present (may be zero if previous packet contained it)
						result.extend_from_slice(&data);
					}
					log::trace!(
						"Got all packets size is now {} of {}",
						result.len(),
						expected_size
					);
				} else {
					return Err(Error::UnintelligibleReply {
						reply: std::sync::Arc::new(msg),
						why: "Expected binary data but got something else",
					});
				}
			} else {
				// anything else is an error
				return Err(Error::CameraServiceUnavailable {
					id: msg.meta.msg_id,
					code: msg.meta.response_code,
				});
			}

			log::trace!("Snapshot received: {} of {}", result.len(), expected_size);

			// A truncated snapshot is a real bug, not a tracing nicety.
			// Surface it so callers (oneshot snapshot, MQTT preview,
			// startup-wake) can fail-loud rather than write a half-JPEG
			// to disk / publish a torn frame to HA.
			if result.len() != expected_size {
				log::error!(
					"Snap truncated: got {} bytes, expected {}",
					result.len(),
					expected_size
				);
				return Err(Error::UnintelligibleReply {
					reply: std::sync::Arc::new(Bc {
						meta: BcMeta {
							msg_id: MSG_ID_SNAP,
							channel_id: self.channel_id,
							msg_num,
							stream_type: 0,
							response_code: 201,
							class: 0x6414,
						},
						body: BcBody::ModernMsg(ModernMsg {
							extension: None,
							payload: None,
						}),
					}),
					why: "Snap truncated: chunk total did not match advertised picture_size",
				});
			}

			Ok(result)
		} else {
			Err(Error::UnintelligibleReply {
				reply: std::sync::Arc::new(msg),
				why: "Expected Snap xml but it was not received",
			})
		}
	}
}

/// The two places a snapshot's binary chunks can arrive (#15): the
/// subscription for the request's msg_num, or the msg-id wildcard for a
/// new msg_num. Which one the recorder uses is settled by the first
/// chunk; every later chunk is read from that same subscription.
///
/// The wildcard is shared by the whole connection, so it is held only
/// until that choice: once the chunks come on the request's msg_num it
/// is dropped, so another snapshot can take it. If another snapshot
/// holds it (`SimultaneousSubscription`) this one waits on the request's
/// msg_num alone. A chunk on a new msg_num is taken only if it starts a
/// picture: one left over from an aborted snapshot would otherwise be
/// assembled into this one.
///
/// While the wildcard is replaced after such a leftover, this snapshot's
/// first chunk can slip past (the dispatcher drops a chunk nobody
/// subscribes to, #18). Its later chunks then come on a second new
/// msg_num without a picture start, and the snapshot fails at once
/// instead of waiting for the timeout. (Leftovers of two aborted
/// snapshots, on two msg_nums, fail it the same way: an error, never a
/// wrong picture.)
struct SnapChunks<'a> {
	conn: &'a BcConnection,
	on_request: BcSubscription<'a>,
	/// The wildcard while choosing; `None` once given up.
	on_new: Option<BcSubscription<'a>>,
	/// `None` until the first chunk; then whether it came on the
	/// request's msg_num.
	use_request: Option<bool>,
	/// The msg_num of the leftover chunks skipped so far.
	stale_num: Option<u16>,
}

/// What the first wait for a chunk returned, and from where.
enum First {
	Request(Result<Bc>),
	New(Result<Bc>),
}

impl<'a> SnapChunks<'a> {
	fn new(
		conn: &'a BcConnection,
		on_request: BcSubscription<'a>,
		on_new: BcSubscription<'a>,
	) -> Self {
		Self {
			conn,
			on_request,
			on_new: Some(on_new),
			use_request: None,
			stale_num: None,
		}
	}

	/// The next chunk message.
	///
	/// # Errors
	/// Whatever the chosen subscription's `recv` returns (for example
	/// `DroppedSubscriber` when the connection closes).
	async fn next(&mut self) -> Result<Bc> {
		match (self.use_request, self.on_new.as_mut()) {
			(Some(true), _) => self.on_request.recv().await,
			(Some(false), Some(on_new)) => on_new.recv().await,
			(Some(false), None) => Err(Error::DroppedSubscriber),
			(None, _) => self.first().await,
		}
	}

	/// The first chunk, from whichever subscription delivers one that
	/// belongs to this snapshot.
	async fn first(&mut self) -> Result<Bc> {
		loop {
			// Both `recv`s are cancel-safe (an mpsc stream), so the
			// branch that loses keeps its queue intact.
			let got = match self.on_new.as_mut() {
				Some(on_new) => tokio::select! {
					m = self.on_request.recv() => First::Request(m),
					m = on_new.recv() => First::New(m),
				},
				None => First::Request(self.on_request.recv().await),
			};
			match got {
				First::Request(m) => {
					let msg = m?;
					log::debug!("Snap chunks on the request's msg_num {}", msg.meta.msg_num);
					self.use_request = Some(true);
					self.on_new = None;
					return Ok(msg);
				}
				First::New(Err(e)) => {
					// Typically another snapshot holds the wildcard: the
					// chunks can still come on the request's msg_num.
					log::debug!("Snap: no wildcard ({e}); waiting on the request's msg_num");
					self.on_new = None;
				}
				First::New(Ok(msg)) if !stale_chunk(&msg) => {
					log::debug!("Snap chunks on new msg_num {}", msg.meta.msg_num);
					self.use_request = Some(false);
					return Ok(msg);
				}
				First::New(Ok(msg)) => {
					if self.stale_num.is_some_and(|n| n != msg.meta.msg_num) {
						return Err(Error::UnintelligibleReply {
							reply: std::sync::Arc::new(msg),
							why: "Snap: chunks without a picture start on a second new msg_num \
							      (the picture's first chunk was lost)",
						});
					}
					self.stale_num = Some(msg.meta.msg_num);
					log::debug!(
						"Snap: ignoring a chunk on msg_num {} that doesn't start a picture",
						msg.meta.msg_num
					);
					// The dispatcher bound the wildcard to that stale
					// msg_num: take a fresh one (before the old one goes,
					// so there is no moment without one).
					self.on_new = Some(self.conn.subscribe_to_id(MSG_ID_SNAP).await?);
				}
			}
		}
	}
}

/// JPEG start-of-image marker: every snapshot picture begins with it.
const JPEG_START: [u8; 2] = [0xFF, 0xD8];

/// A chunk (200 or 201) on a new msg_num that can't be a snapshot's
/// first: it has no binary data starting with a JPEG start-of-image
/// marker (FF D8), so it is the middle or end of another snapshot's
/// picture (an empty 201 is the end of one). An error code is let through
/// for `get_snapshot` to judge, so a refusal still fails loudly instead
/// of being waited past. A malformed chunk on the request's own msg_num
/// never comes here and fails loudly too.
fn stale_chunk(msg: &Bc) -> bool {
	matches!(msg.meta.response_code, 200 | 201)
		&& !matches!(
			&msg.body,
			BcBody::ModernMsg(ModernMsg {
				payload: Some(BcPayloads::Binary(data)),
				..
			}) if data.starts_with(&JPEG_START)
		)
}

#[cfg(test)]
mod tests {
	use super::*;

	// The scripted `MockConnection` covers the error paths, the
	// multi-chunk happy path and the #15 chunk handoff (chunks on the
	// request's msg_num or a new one, at once or later). Which msg_num a
	// real recorder uses is confirmed by the live probe.
	#[tokio::test]
	async fn get_snapshot_missing_ability_returns_err() {
		// Fresh camera with no abilities populated → the new
		// `has_ability_ro("preview")` gate must short-circuit with
		// MissingAbility (exit code 6 "unsupported"), not the generic
		// protocol-error fallthrough.
		let mock = MockConnection::new().build().await;
		let cam = BcCamera::from_mock_connection(mock).await;
		let err = cam.get_snapshot().await.expect_err("should fail");
		assert!(matches!(err, Error::MissingAbility { .. }));
	}

	#[tokio::test]
	async fn get_snapshot_non_200_returns_err() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SNAP)
			.reply_with(|req| reply_err_code(req, 500))
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("preview", false).await;
		let err = cam.get_snapshot().await.expect_err("should fail");
		assert!(matches!(
			err,
			Error::CameraServiceUnavailable { code: 500, .. }
		));
	}

	#[tokio::test]
	async fn get_snapshot_missing_snap_xml_returns_err() {
		// 200 OK but no `snap` xml in the payload -> UnintelligibleReply.
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SNAP)
			.reply_with(|req| {
				crate::bc_protocol::connection::mock::reply_200_xml(req, BcXml::default())
			})
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("preview", false).await;
		let err = cam.get_snapshot().await.expect_err("should fail");
		assert!(matches!(err, Error::UnintelligibleReply { .. }));
	}

	/// Build a synthetic binary-chunk reply on `MSG_ID_SNAP`.
	fn binary_chunk(msg_num: u16, code: u16, data: Vec<u8>) -> Bc {
		Bc {
			meta: BcMeta {
				msg_id: MSG_ID_SNAP,
				channel_id: 0,
				msg_num,
				stream_type: 0,
				response_code: code,
				class: 0x6414,
			},
			body: BcBody::ModernMsg(ModernMsg {
				extension: Some(Extension {
					binary_data: Some(1),
					..Default::default()
				}),
				payload: Some(BcPayloads::Binary(data)),
			}),
		}
	}

	#[tokio::test]
	async fn get_snapshot_happy_path_multi_chunk() {
		// 3 chunks totalling 6 bytes → one 200 chunk, then the 201
		// terminator with the last chunk.
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SNAP)
			.reply_with(|req| {
				crate::bc_protocol::connection::mock::reply_200_xml(
					req,
					BcXml {
						snap: Some(Snap {
							version: "1.1".to_string(),
							channel_id: 0,
							logic_channel: Some(0),
							time: 0,
							full_frame: Some(0),
							stream_type: Some("main".to_string()),
							file_name: Some("snap.jpg".to_string()),
							picture_size: Some(6),
						}),
						..Default::default()
					},
				)
			})
			.build()
			.await;
		let injector = mock.injector();
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("preview", false).await;

		// Race: the client sends the initial request, then drops the
		// msg_num-scoped subscriber and `subscribe_to_id`s. Inject the
		// chunks after a short yield loop so the `AddSubscriber`
		// PollCommand lands first.
		let injector_task = tokio::spawn(async move {
			tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
			// Two chunks with the same msg_num so the `subscribe_to_id`
			// "upgrade None → Some(msg_num)" path delivers both.
			injector
				.push(binary_chunk(42, 200, vec![0xFF, 0xD8, 0xBE]))
				.await;
			injector
				.push(binary_chunk(42, 201, vec![0xEF, 0xCA, 0xFE]))
				.await;
		});

		let bytes =
			tokio::time::timeout(tokio::time::Duration::from_millis(500), cam.get_snapshot())
				.await
				.expect("did not hang")
				.expect("ok");
		assert_eq!(bytes, vec![0xFF, 0xD8, 0xBE, 0xEF, 0xCA, 0xFE]);
		injector_task.await.ok();
	}

	#[tokio::test]
	async fn get_snapshot_terminator_not_201_returns_err() {
		// Second chunk has code 500 — not 200 (more) and not 201
		// (done) → CameraServiceUnavailable.
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SNAP)
			.reply_with(|req| {
				crate::bc_protocol::connection::mock::reply_200_xml(
					req,
					BcXml {
						snap: Some(Snap {
							version: "1.1".to_string(),
							channel_id: 0,
							logic_channel: Some(0),
							time: 0,
							full_frame: Some(0),
							stream_type: Some("main".to_string()),
							file_name: Some("snap.jpg".to_string()),
							picture_size: Some(4),
						}),
						..Default::default()
					},
				)
			})
			.build()
			.await;
		let injector = mock.injector();
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("preview", false).await;

		tokio::spawn(async move {
			tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
			injector.push(binary_chunk(42, 500, vec![])).await;
		});
		let err = tokio::time::timeout(tokio::time::Duration::from_millis(500), cam.get_snapshot())
			.await
			.expect("did not hang")
			.expect_err("should fail");
		assert!(matches!(
			err,
			Error::CameraServiceUnavailable { code: 500, .. }
		));
	}

	#[tokio::test]
	async fn get_snapshot_oversized_picture_size_is_rejected_upfront() {
		// Camera advertises a picture_size > 16 MiB (MAX_SNAPSHOT_BYTES).
		// We must reject before opening the binary-chunk subscription so
		// a malicious or buggy camera reply can never OOM the process.
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SNAP)
			.reply_with(|req| {
				crate::bc_protocol::connection::mock::reply_200_xml(
					req,
					BcXml {
						snap: Some(Snap {
							version: "1.1".to_string(),
							channel_id: 0,
							logic_channel: Some(0),
							time: 0,
							full_frame: Some(0),
							stream_type: Some("main".to_string()),
							file_name: Some("huge.jpg".to_string()),
							picture_size: Some(32 * 1024 * 1024),
						}),
						..Default::default()
					},
				)
			})
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("preview", false).await;
		let err = cam.get_snapshot().await.expect_err("should fail");
		assert!(matches!(
			err,
			Error::CameraServiceUnavailable {
				id: MSG_ID_SNAP,
				code: 200,
			}
		));
	}

	#[tokio::test]
	async fn get_snapshot_terminator_missing_binary_returns_err() {
		// 201 terminator without the binary_data extension, on the request's
		// own msg_num → UnintelligibleReply. (On a new msg_num it
		// would be another snapshot's leftover.)
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SNAP)
			.reply_with_many(|req| {
				let mut chunk = binary_chunk(req.meta.msg_num, 201, vec![]);
				chunk.body = BcBody::ModernMsg(ModernMsg {
					extension: None,
					payload: None,
				});
				vec![snap_xml_reply(req, 4), chunk]
			})
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("preview", false).await;
		let err = tokio::time::timeout(tokio::time::Duration::from_millis(500), cam.get_snapshot())
			.await
			.expect("did not hang")
			.expect_err("should fail");
		assert!(matches!(err, Error::UnintelligibleReply { .. }));
	}

	/// Truncated snapshot (chunk total < advertised picture_size)
	/// must surface as `UnintelligibleReply` so callers fail loud
	/// rather than write a half-JPEG to disk.
	#[tokio::test]
	async fn get_snapshot_truncated_returns_err() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SNAP)
			.reply_with(|req| {
				crate::bc_protocol::connection::mock::reply_200_xml(
					req,
					BcXml {
						snap: Some(Snap {
							version: "1.1".to_string(),
							channel_id: 0,
							logic_channel: Some(0),
							time: 0,
							full_frame: Some(0),
							stream_type: Some("main".to_string()),
							file_name: Some("snap.jpg".to_string()),
							picture_size: Some(8),
						}),
						..Default::default()
					},
				)
			})
			.build()
			.await;
		let injector = mock.injector();
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("preview", false).await;

		// Camera advertises 8 bytes but only 4 arrive across the
		// 200/201 sequence.
		tokio::spawn(async move {
			tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
			injector.push(binary_chunk(42, 200, vec![0xFF, 0xD8])).await;
			injector.push(binary_chunk(42, 201, vec![0xCC, 0xDD])).await;
		});
		let err = tokio::time::timeout(tokio::time::Duration::from_millis(500), cam.get_snapshot())
			.await
			.expect("did not hang")
			.expect_err("must surface truncation");
		assert!(
			matches!(err, Error::UnintelligibleReply { .. }),
			"truncated snapshot should be UnintelligibleReply, got {err:?}"
		);
	}

	#[tokio::test]
	async fn get_snapshot_chunk_missing_binary_returns_err() {
		// First chunk: 200 with no binary payload, on the request's
		// own msg_num → UnintelligibleReply. (On a new msg_num it
		// would be another snapshot's leftover.)
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SNAP)
			.reply_with_many(|req| {
				let mut chunk = binary_chunk(req.meta.msg_num, 200, vec![]);
				chunk.body = BcBody::ModernMsg(ModernMsg {
					extension: None,
					payload: None,
				});
				vec![snap_xml_reply(req, 4), chunk]
			})
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("preview", false).await;
		let err = tokio::time::timeout(tokio::time::Duration::from_millis(500), cam.get_snapshot())
			.await
			.expect("did not hang")
			.expect_err("should fail");
		assert!(matches!(err, Error::UnintelligibleReply { .. }));
	}

	// #15 regressions: the recorder sends the first binary chunks right
	// behind the XML reply, either on the request's msg_num or on a new
	// one. Before the fix, whole 10 000-byte chunks were lost in the
	// handoff between the two subscriptions, so the total came up short
	// by a round number.

	const SPLIT_PICTURE: u32 = 25_000;

	fn snap_xml_reply(req: &Bc, size: u32) -> Bc {
		crate::bc_protocol::connection::mock::reply_200_xml(
			req,
			BcXml {
				snap: Some(Snap {
					version: "1.1".to_string(),
					channel_id: 0,
					logic_channel: Some(0),
					time: 0,
					full_frame: Some(0),
					stream_type: Some("main".to_string()),
					file_name: Some("snap.jpg".to_string()),
					picture_size: Some(size),
				}),
				..Default::default()
			},
		)
	}

	/// The msg_num the chunks arrive on: the request's, or a new one.
	fn chunk_num(req: &Bc, same_num: bool) -> u16 {
		if same_num {
			req.meta.msg_num
		} else {
			req.meta.msg_num.wrapping_add(7)
		}
	}

	/// Runs `get_snapshot` against a recorder that answers with the XML
	/// reply plus the first chunk at once and, unless `burst`, pushes
	/// the remaining two chunks 50 ms later (`burst` sends them all at
	/// once with the reply).
	async fn snapshot_with_chunks(same_num: bool, burst: bool) -> Result<Vec<u8>> {
		let num = std::sync::Arc::new(std::sync::Mutex::new(0u16));
		let seen = num.clone();
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SNAP)
			.reply_with_many(move |req| {
				let n = chunk_num(req, same_num);
				*seen.lock().unwrap() = n;
				let mut replies = vec![
					snap_xml_reply(req, SPLIT_PICTURE),
					binary_chunk(n, 200, picture_start(10_000)),
				];
				if burst {
					replies.push(binary_chunk(n, 200, vec![2; 10_000]));
					replies.push(binary_chunk(n, 201, vec![3; 5_000]));
				}
				replies
			})
			.build()
			.await;
		let injector = mock.injector();
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("preview", false).await;
		if !burst {
			tokio::spawn(async move {
				tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
				let n = *num.lock().unwrap();
				injector.push(binary_chunk(n, 200, vec![2; 10_000])).await;
				injector.push(binary_chunk(n, 201, vec![3; 5_000])).await;
			});
		}
		tokio::time::timeout(tokio::time::Duration::from_millis(1000), cam.get_snapshot())
			.await
			.unwrap_or(Err(Error::Other("timed out")))
	}

	/// A first chunk of `len` bytes: the JPEG marker, then 1s.
	fn picture_start(len: usize) -> Vec<u8> {
		let mut v = vec![1; len];
		v[..2].copy_from_slice(&JPEG_START);
		v
	}

	fn assert_whole_picture(r: Result<Vec<u8>>) {
		let picture = r.expect("whole picture");
		assert_eq!(picture.len(), SPLIT_PICTURE as usize);
		// The chunks are in order: the marker and 1s (10 000), 10 000 x 2,
		// 5 000 x 3.
		assert_eq!(picture[..3], [0xFF, 0xD8, 1]);
		assert_eq!(picture[10_000], 2);
		assert_eq!(picture[20_000], 3);
	}

	#[tokio::test]
	async fn snapshot_split_chunks_on_request_msg_num() {
		assert_whole_picture(snapshot_with_chunks(true, false).await);
	}

	#[tokio::test]
	async fn snapshot_split_chunks_on_new_msg_num() {
		assert_whole_picture(snapshot_with_chunks(false, false).await);
	}

	#[tokio::test]
	async fn snapshot_burst_chunks_on_request_msg_num() {
		assert_whole_picture(snapshot_with_chunks(true, true).await);
	}

	#[tokio::test]
	async fn snapshot_burst_chunks_on_new_msg_num() {
		assert_whole_picture(snapshot_with_chunks(false, true).await);
	}

	/// Leftovers of an aborted snapshot (the middle and end of its
	/// picture, on another msg_num) arrive before this snapshot's chunks:
	/// they are skipped, not assembled.
	#[tokio::test]
	async fn snapshot_skips_another_snapshots_leftover_chunks() {
		let num = std::sync::Arc::new(std::sync::Mutex::new(0u16));
		let seen = num.clone();
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SNAP)
			.reply_with_many(move |req| {
				*seen.lock().unwrap() = chunk_num(req, false);
				let stale = req.meta.msg_num.wrapping_add(3);
				vec![
					snap_xml_reply(req, SPLIT_PICTURE),
					binary_chunk(stale, 200, vec![9; 10_000]),
					binary_chunk(stale, 201, vec![9; 100]),
				]
			})
			.build()
			.await;
		let injector = mock.injector();
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("preview", false).await;
		tokio::spawn(async move {
			tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
			let n = *num.lock().unwrap();
			injector
				.push(binary_chunk(n, 200, picture_start(10_000)))
				.await;
			injector.push(binary_chunk(n, 200, vec![2; 10_000])).await;
			injector.push(binary_chunk(n, 201, vec![3; 5_000])).await;
		});
		let r = tokio::time::timeout(tokio::time::Duration::from_millis(1000), cam.get_snapshot())
			.await
			.unwrap_or(Err(Error::Other("timed out")));
		assert_whole_picture(r);
	}

	/// Two snapshots at once on one connection: the second can't get the
	/// wildcard (`SimultaneousSubscription`) while the first holds it, and
	/// must still read its chunks on its request's msg_num.
	#[tokio::test]
	async fn concurrent_snapshots_both_complete() {
		let first = std::sync::Arc::new(std::sync::Mutex::new(0u16));
		let seen = first.clone();
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SNAP)
			// The first request's chunks come later, so it holds the
			// wildcard while the second one runs.
			.reply_with_many(move |req| {
				*seen.lock().unwrap() = req.meta.msg_num;
				vec![snap_xml_reply(req, SPLIT_PICTURE)]
			})
			.expect_msg(MSG_ID_SNAP)
			.reply_with_many(|req| {
				let n = req.meta.msg_num;
				vec![
					snap_xml_reply(req, SPLIT_PICTURE),
					binary_chunk(n, 200, picture_start(10_000)),
					binary_chunk(n, 200, vec![2; 10_000]),
					binary_chunk(n, 201, vec![3; 5_000]),
				]
			})
			.build()
			.await;
		let injector = mock.injector();
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("preview", false).await;
		tokio::spawn(async move {
			tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
			let n = *first.lock().unwrap();
			injector
				.push(binary_chunk(n, 200, picture_start(10_000)))
				.await;
			injector.push(binary_chunk(n, 200, vec![2; 10_000])).await;
			injector.push(binary_chunk(n, 201, vec![3; 5_000])).await;
		});
		let snap = || async {
			tokio::time::timeout(tokio::time::Duration::from_millis(1000), cam.get_snapshot())
				.await
				.unwrap_or(Err(Error::Other("timed out")))
		};
		let (a, b) = tokio::join!(snap(), snap());
		assert_whole_picture(a);
		assert_whole_picture(b);
	}

	/// A whole picture of `SPLIT_PICTURE` bytes filled with `fill` after
	/// the JPEG marker, as three chunks on `n` (two 200s and the 201).
	fn picture_chunks(n: u16, fill: u8) -> Vec<Bc> {
		let mut start = vec![fill; 10_000];
		start[..2].copy_from_slice(&JPEG_START);
		vec![
			binary_chunk(n, 200, start),
			binary_chunk(n, 200, vec![fill; 10_000]),
			binary_chunk(n, 201, vec![fill; 5_000]),
		]
	}

	fn assert_picture_of(r: Result<Vec<u8>>, fill: u8) {
		let picture = r.expect("whole picture");
		assert_eq!(picture.len(), SPLIT_PICTURE as usize);
		assert_eq!(picture[..2], JPEG_START);
		assert!(
			picture[2..].iter().all(|&b| b == fill),
			"picture of another snapshot (expected fill {fill})"
		);
	}

	/// Two snapshots at once, and the recorder answers both on new
	/// msg_nums: they run one after the other, so each gets its own
	/// picture (before, the first took the second's chunks and the
	/// second waited forever).
	#[tokio::test]
	async fn concurrent_snapshots_on_new_msg_nums_get_their_own_pictures() {
		let first = std::sync::Arc::new(std::sync::Mutex::new(0u16));
		let seen = first.clone();
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SNAP)
			.reply_with_many(move |req| {
				*seen.lock().unwrap() = chunk_num(req, false);
				vec![snap_xml_reply(req, SPLIT_PICTURE)]
			})
			.expect_msg(MSG_ID_SNAP)
			.reply_with_many(|req| {
				let mut replies = vec![snap_xml_reply(req, SPLIT_PICTURE)];
				replies.extend(picture_chunks(chunk_num(req, false), 0xBB));
				replies
			})
			.build()
			.await;
		let injector = mock.injector();
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("preview", false).await;
		tokio::spawn(async move {
			tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
			let n = *first.lock().unwrap();
			for chunk in picture_chunks(n, 0xAA) {
				injector.push(chunk).await;
			}
		});
		let snap = || async {
			tokio::time::timeout(tokio::time::Duration::from_millis(1000), cam.get_snapshot())
				.await
				.unwrap_or(Err(Error::Other("timed out")))
		};
		let a = snap();
		let b = async {
			// Let the first request go out first.
			tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
			snap().await
		};
		let (a, b) = tokio::join!(a, b);
		assert_picture_of(a, 0xAA);
		assert_picture_of(b, 0xBB);
	}

	/// A recorder that never sends the chunks: `get_snapshot` gives up
	/// on its own with `Timeout` instead of waiting forever.
	#[tokio::test(start_paused = true)]
	async fn snapshot_without_chunks_times_out() {
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SNAP)
			.reply_with_many(|req| vec![snap_xml_reply(req, SPLIT_PICTURE)])
			.build()
			.await;
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("preview", false).await;
		let r = tokio::time::timeout(SNAPSHOT_TIMEOUT * 2, cam.get_snapshot())
			.await
			.expect("get_snapshot must time out by itself");
		assert!(matches!(r, Err(Error::Timeout(_))), "got {r:?}");
	}

	/// A leftover 201 with no data and a leftover 200 with no binary
	/// payload, on another msg_num, come before this snapshot's chunks:
	/// both are skipped (before, the 201 was taken as the whole picture).
	#[tokio::test]
	async fn snapshot_skips_leftover_chunks_without_picture_data() {
		let num = std::sync::Arc::new(std::sync::Mutex::new(0u16));
		let seen = num.clone();
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SNAP)
			.reply_with_many(move |req| {
				let stale = req.meta.msg_num.wrapping_add(3);
				let mut empty_200 = binary_chunk(stale, 200, vec![]);
				if let BcBody::ModernMsg(m) = &mut empty_200.body {
					m.payload = None;
				}
				let mut empty_201 = binary_chunk(stale, 201, vec![]);
				if let BcBody::ModernMsg(m) = &mut empty_201.body {
					m.payload = None;
				}
				*seen.lock().unwrap() = chunk_num(req, false);
				vec![snap_xml_reply(req, SPLIT_PICTURE), empty_200, empty_201]
			})
			.build()
			.await;
		let injector = mock.injector();
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("preview", false).await;
		tokio::spawn(async move {
			tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
			let n = *num.lock().unwrap();
			for chunk in picture_chunks(n, 0xCC) {
				injector.push(chunk).await;
			}
		});
		let r = tokio::time::timeout(tokio::time::Duration::from_millis(1000), cam.get_snapshot())
			.await
			.unwrap_or(Err(Error::Other("timed out")));
		assert_picture_of(r, 0xCC);
	}

	/// After a leftover chunk, this snapshot's first chunk can be lost
	/// while the wildcard is replaced: its later chunks (another new
	/// msg_num, no JPEG start) make it fail at once rather than wait.
	#[tokio::test(start_paused = true)]
	async fn snapshot_fails_fast_when_its_first_chunk_was_lost() {
		let num = std::sync::Arc::new(std::sync::Mutex::new(0u16));
		let seen = num.clone();
		let mock = MockConnection::new()
			.expect_msg(MSG_ID_SNAP)
			.reply_with_many(move |req| {
				*seen.lock().unwrap() = chunk_num(req, false);
				let stale = req.meta.msg_num.wrapping_add(3);
				vec![
					snap_xml_reply(req, SPLIT_PICTURE),
					binary_chunk(stale, 200, vec![9; 10_000]),
				]
			})
			.build()
			.await;
		let injector = mock.injector();
		let cam = BcCamera::from_mock_connection(mock).await;
		cam.test_set_ability("preview", false).await;
		tokio::spawn(async move {
			tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
			let n = *num.lock().unwrap();
			// This snapshot's FF D8 chunk never arrives.
			injector.push(binary_chunk(n, 200, vec![2; 10_000])).await;
			injector.push(binary_chunk(n, 201, vec![3; 5_000])).await;
		});
		let started = tokio::time::Instant::now();
		let r = cam.get_snapshot().await;
		assert!(
			matches!(r, Err(Error::UnintelligibleReply { .. })),
			"got {r:?}"
		);
		assert!(started.elapsed() < SNAPSHOT_TIMEOUT, "waited for the timeout");
	}
}
