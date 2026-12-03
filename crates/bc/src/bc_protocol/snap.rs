// use futures::{StreamExt, TryStreamExt};

use super::{connection::BcSubscription, BcCamera, Error, Result};
use crate::bc::{model::*, xml::*};

#[cfg(test)]
use crate::bc_protocol::connection::mock::{reply_err_code, MockConnection};

impl BcCamera {
	/// Get the snapshot image
	pub async fn get_snapshot(&self) -> Result<Vec<u8>> {
		// Gate on the `preview` ability — every Reolink camera that
		// produces a snapshot also advertises preview (the snap path
		// pulls a JPEG out of the same imager pipeline). Without this
		// gate, a `MissingAbility` outcome surfaces as the generic
		// `CameraServiceUnavailable` and the CLI exit code maps to 5
		// (protocol) instead of the more accurate 6 (unsupported).
		self.has_ability_ro("preview").await?;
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
			let mut chunks = SnapChunks::new(sub_get, chunk_sub);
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
struct SnapChunks<'a> {
	on_request: BcSubscription<'a>,
	on_new: BcSubscription<'a>,
	/// `None` until the first chunk; then whether it came on the
	/// request's msg_num.
	use_request: Option<bool>,
}

impl<'a> SnapChunks<'a> {
	fn new(on_request: BcSubscription<'a>, on_new: BcSubscription<'a>) -> Self {
		Self {
			on_request,
			on_new,
			use_request: None,
		}
	}

	/// The next chunk message.
	///
	/// # Errors
	/// Whatever the chosen subscription's `recv` returns (for example
	/// `DroppedSubscriber` when the connection closes).
	async fn next(&mut self) -> Result<Bc> {
		match self.use_request {
			Some(true) => self.on_request.recv().await,
			Some(false) => self.on_new.recv().await,
			None => {
				// Both `recv`s are cancel-safe (an mpsc stream), so the
				// branch that loses keeps its queue intact.
				let (msg, use_request) = tokio::select! {
					m = self.on_request.recv() => (m?, true),
					m = self.on_new.recv() => (m?, false),
				};
				if use_request {
					log::debug!("Snap chunks on the request's msg_num {}", msg.meta.msg_num);
				} else {
					log::debug!("Snap chunks on new msg_num {}", msg.meta.msg_num);
				}
				self.use_request = Some(use_request);
				Ok(msg)
			}
		}
	}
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
				.push(binary_chunk(42, 200, vec![0xDE, 0xAD, 0xBE]))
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
		assert_eq!(bytes, vec![0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE]);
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
		// 201 terminator with no binary_data extension → UnintelligibleReply.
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
			// 201 terminator without `binary_data: Some(1)` extension →
			// UnintelligibleReply.
			injector
				.push(Bc {
					meta: BcMeta {
						msg_id: MSG_ID_SNAP,
						channel_id: 0,
						msg_num: 42,
						stream_type: 0,
						response_code: 201,
						class: 0x6414,
					},
					body: BcBody::ModernMsg(ModernMsg {
						extension: None,
						payload: None,
					}),
				})
				.await;
		});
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
			injector.push(binary_chunk(42, 200, vec![0xAA, 0xBB])).await;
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
		// First chunk arrives with response_code 200 but no binary
		// payload → UnintelligibleReply.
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
			// 200 with no binary payload — UnintelligibleReply.
			injector
				.push(Bc {
					meta: BcMeta {
						msg_id: MSG_ID_SNAP,
						channel_id: 0,
						msg_num: 42,
						stream_type: 0,
						response_code: 200,
						class: 0x6414,
					},
					body: BcBody::ModernMsg(ModernMsg {
						extension: None,
						payload: None,
					}),
				})
				.await;
		});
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
					binary_chunk(n, 200, vec![1; 10_000]),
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

	fn assert_whole_picture(r: Result<Vec<u8>>) {
		let picture = r.expect("whole picture");
		assert_eq!(picture.len(), SPLIT_PICTURE as usize);
		// The chunks are in order: 10 000 x 1, 10 000 x 2, 5 000 x 3.
		assert_eq!(picture[0], 1);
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
}
