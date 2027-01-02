use super::model::*;
use crate::Error;
use bytes::{Buf, BytesMut};
use log::*;
use nom::{
	bytes::streaming::take, combinator::*, error::context as error_context, number::streaming::*,
	sequence::*, Parser,
};

type IResult<I, O, E = nom::error::VerboseError<I>> = Result<(I, O), nom::Err<E>>;

impl Bc {
	/// Returns Ok(deserialized data, the amount of data consumed)
	/// Can then use this as the amount that should be remove from a buffer
	pub(crate) fn deserialize(context: &BcContext, buf: &mut BytesMut) -> Result<Bc, Error> {
		let parser = BcParser { context };
		let (result, amount) = match consumed(parser)(buf) {
			Ok((_, (parsed_buff, result))) => Ok((result, parsed_buff.len())),
			Err(e) => Err(Error::from(e)),
		}?;

		buf.advance(amount);
		Ok(result)
	}
}

struct BcParser<'a> {
	context: &'a BcContext,
}

impl<'a> Parser<&'a [u8], Bc, nom::error::VerboseError<&'a [u8]>> for BcParser<'a> {
	fn parse(&mut self, buf: &'a [u8]) -> IResult<&'a [u8], Bc> {
		bc_msg(self.context, buf)
	}
}

fn bc_msg<'a>(context: &BcContext, buf: &'a [u8]) -> IResult<&'a [u8], Bc> {
	let (buf, header) = bc_header(buf)?;
	let (buf, body) = bc_body(context, &header, buf)?;

	let bc = Bc {
		meta: header.to_meta(),
		body,
	};

	Ok((buf, bc))
}

fn bc_body<'a>(context: &BcContext, header: &BcHeader, buf: &'a [u8]) -> IResult<&'a [u8], BcBody> {
	if header.is_modern() {
		let (buf, body) = bc_modern_msg(context, header, buf)?;
		Ok((buf, BcBody::ModernMsg(body)))
	} else {
		// nvrlink patch: honour body_len. The official apps send the initial (nonce
		// request) login with an empty body; reading a fixed 64 bytes regardless
		// swallowed the start of the next message.
		let (buf, body) = match header.msg_id {
			MSG_ID_LOGIN if header.body_len >= 64 => {
				let (buf, body) = bc_legacy_login_msg(buf)?;
				// Whatever follows the two hashes still belongs to this message.
				let (buf, _) = take(header.body_len - 64)(buf)?;
				(buf, body)
			}
			_ => {
				let (buf, _) = take(header.body_len)(buf)?;
				(buf, LegacyMsg::UnknownMsg)
			}
		};
		Ok((buf, BcBody::LegacyMsg(body)))
	}
}

fn hex32<'a>() -> impl FnMut(&'a [u8]) -> IResult<&'a [u8], String> {
	map_res(take(32usize), |slice: &'a [u8]| {
		String::from_utf8(slice.to_vec())
	})
}

fn bc_legacy_login_msg(buf: &'_ [u8]) -> IResult<&'_ [u8], LegacyMsg> {
	let (buf, username) = hex32()(buf)?;
	let (buf, password) = hex32()(buf)?;

	Ok((buf, LegacyMsg::LoginMsg { username, password }))
}

/// Say that a message's XML could not be parsed, without saying what was in it: messages
/// can hold user names, passwords and tokens, and users attach their logs to bug reports
/// (nvrlink patch). The contents are there at trace level only, and never those that can
/// hold passwords in plain text.
fn log_unparsed(part: &str, msg_id: u32, contents: &[u8], why: &dyn std::fmt::Display) {
	error!("{}", unparsed(part, msg_id, contents, why));
	if !has_passwords(msg_id) {
		trace!("It was: {:?}", String::from_utf8_lossy(contents));
	}
}

/// The list of users, which devices send with their passwords, and settings that can hold
/// those of a server.
fn has_passwords(msg_id: u32) -> bool {
	matches!(msg_id, MSG_ID_GET_ABILITY_SUPPORT | MSG_ID_UPDATE_USER_LIST)
		|| is_private_setting(msg_id)
}

fn unparsed(part: &str, msg_id: u32, contents: &[u8], why: &dyn std::fmt::Display) -> String {
	format!(
		"{part} of message {msg_id} ({} bytes) could not be parsed: {why}",
		contents.len()
	)
}

fn bc_modern_msg<'a>(
	context: &BcContext,
	header: &BcHeader,
	buf: &'a [u8],
) -> IResult<&'a [u8], ModernMsg> {
	use nom::{
		error::{ContextError, ErrorKind, ParseError},
		Err,
	};

	fn make_error<I, E>(input: I, ctx: &'static str, kind: ErrorKind) -> E
	where
		I: std::marker::Copy,
		E: ParseError<I> + ContextError<I>,
	{
		E::add_context(input, ctx, E::from_error_kind(input, kind))
	}

	// If missing payload_offset treat all as payload
	let ext_len = header.payload_offset.unwrap_or_default();

	// Validate the wire fields against each other before subtracting.
	// `body_len` and `payload_offset` come straight from the on-wire
	// header — a hostile peer (or a corrupted relay packet) can set
	// `payload_offset > body_len`, which underflows in debug builds and
	// wraps to ~4 GiB in release. The streaming `take()` then returns
	// `Incomplete` and the codec keeps growing its read buffer toward
	// 4 GiB before failing — practical OOM DoS on a memory-constrained
	// host. Reject explicitly with a typed parse error so the camera
	// task drops the packet instead of expanding to fill RAM.
	if ext_len > header.body_len {
		return Err(Err::Failure(make_error(
			buf,
			"payload_offset > body_len",
			ErrorKind::Verify,
		)));
	}
	let (buf, ext_buf) = take(ext_len)(buf)?;
	let payload_len = header.body_len - ext_len;
	let (buf, payload_buf) = take(payload_len)(buf)?;

	// nvrlink patch: chosen once, for the extension and the payload alike.
	const UNENCRYPTED: EncryptionProtocol = EncryptionProtocol::Unencrypted;
	const BC_ENCRYPTED: EncryptionProtocol = EncryptionProtocol::BCEncrypt;
	let encryption_protocol = match header {
		BcHeader {
			msg_id: 1,
			response_code,
			..
		} if (response_code >> 8) & 0xff == 0xdd => {
			// 0xdd means we are setting the encryption method
			// Durig login, the max encryption is BcEncrypt since
			// the nonce has not been exchanged yet
			match response_code & 0xff {
				0x00 => &UNENCRYPTED,
				_ => &BC_ENCRYPTED,
			}
		}
		BcHeader { msg_id: 1, .. } => {
			match &context.get_encrypted() {
				EncryptionProtocol::Aes { .. } | EncryptionProtocol::FullAes { .. } => {
					// During login max is BcEncrypt
					&BC_ENCRYPTED
				}
				n => *n,
			}
		}
		_ => context.get_encrypted(),
	};

	let decrypted;
	let processed_ext_buf = match encryption_protocol {
		EncryptionProtocol::Unencrypted => ext_buf,
		encryption_protocol => {
			decrypted = encryption_protocol.decrypt(header.channel_id as u32, ext_buf);
			&decrypted
		}
	};

	let mut in_binary = false;
	let mut encrypted_len = None;
	// Now we'll take the buffer that Nom gave a ref to and parse it.
	let extension = if ext_len > 0 {
		// `BcContext.debug` previously dumped the decrypted Extension
		// XML straight to stdout via `println!`. Login replies and
		// every authenticated control message flow through here, so
		// the spew leaked credentials / tokens to whatever process
		// stdout routed to (cron mail, journald, supervisor logs).
		// Routed through `log::trace!` so it stays opt-in via
		// `RUST_LOG=trace` and never lands on stdout.
		if context.debug {
			log::trace!(
				"Extension Txt: {:?}",
				String::from_utf8(processed_ext_buf.to_vec()).unwrap_or("Not Text".to_string())
			);
		}
		// Apply the XML parse function, but throw away the reference to decrypted in the Ok and
		// Err case. This error-error-error thing is the same idiom Nom uses internally.
		let parsed = Extension::try_parse(processed_ext_buf).map_err(|e| {
			log_unparsed("Extension", header.msg_id, processed_ext_buf, &e);
			Err::Error(make_error(
				buf,
				"Unable to parse Extension XML",
				ErrorKind::MapRes,
			))
		})?;
		// nvrlink patch: any value but 0, as the codec has it.
		if let Extension {
			binary_data: Some(1..),
			encrypt_len,
			..
		} = parsed
		{
			// In binary so tell the current context that we need to treat the payload as binary
			in_binary = true;
			encrypted_len = encrypt_len;
		}
		Some(parsed)
	} else {
		None
	};

	// Now to handle the payload block
	// This block can either be xml or binary depending on what the message expects.
	// For our purposes we use try_parse and if all xml based parsers fail we treat
	// As binary
	let payload;
	if payload_len > 0 {
		let processed_payload_buf =
			encryption_protocol.decrypt(header.channel_id as u32, payload_buf);
		if context
			.in_bin_mode
			.contains(&(header.msg_id, header.msg_num))
			|| in_binary {
			payload = match (context.get_encrypted(), encrypted_len) {
				(EncryptionProtocol::FullAes { .. }, Some(encrypted_len)) => {
					// `encrypted_len` is parsed from the camera's
					// `<Extension>` XML — fully attacker-controlled.
					// Without clamping, a hostile peer setting
					// `<encryptLen>4294967295</encryptLen>` (or any value
					// past the actual buffer) drives `[..n]` into a slice
					// OOB panic that kills the camera task. Clamp to the
					// real buffer length; legitimate camera firmware
					// always emits `encryptLen <= ciphertext.len()`.
					let take = (encrypted_len as usize).min(processed_payload_buf.len());
					// nvrlink patch: only the first `encryptLen` bytes are encrypted;
					// the rest of the payload is plaintext and belongs to the stream
					// (NVR playback sends 1024-byte encrypted heads on large packets).
					// Upstream dropped the tail, corrupting those frames.
					let mut out = processed_payload_buf[..take].to_vec();
					out.extend_from_slice(&payload_buf[take..]);
					Some(BcPayloads::Binary(out))
				}
				_ => Some(BcPayloads::Binary(payload_buf.to_vec())),
			};
		} else {
			// Same credential-leak concern as the Extension dump
			// above: login replies + every authenticated control
			// message flow through here. Demoted to `log::trace!`.
			if context.debug && !has_passwords(header.msg_id) {
				log::trace!(
					"Payload Txt: {:?}",
					String::from_utf8(processed_payload_buf.to_vec())
						.unwrap_or("Not Text".to_string())
				);
			}
			let parsed = BcXml::try_parse(processed_payload_buf.as_slice());
			let xml = if is_setting(header.msg_id) {
				// nvrlink patch: kept as text, whether or not the structs understand it.
				let mut xml = parsed.unwrap_or_default();
				xml.raw = Some(String::from_utf8_lossy(&processed_payload_buf).into_owned());
				xml
			} else if is_private_setting(header.msg_id) {
				// The only struct that is used of these. It has no passwords.
				BcXml {
					email_task: parsed.ok().and_then(|xml| xml.email_task),
					private: Some(super::xml::PrivateXml(
						String::from_utf8_lossy(&processed_payload_buf).into_owned(),
					)),
					..Default::default()
				}
			} else {
				parsed.map_err(|e| {
					log_unparsed("Payload", header.msg_id, &processed_payload_buf, &e);
					Err::Error(make_error(
						buf,
						"Unable to parse Payload XML",
						ErrorKind::MapRes,
					))
				})?
			};
			payload = Some(BcPayloads::BcXml(xml));
		}
	} else {
		payload = None;
	}

	Ok((buf, ModernMsg { extension, payload }))
}

/// How much of `buf` to drop after [`Bc::deserialize`] failed on it: the message, when its
/// header makes sense, else everything up to the next thing that looks like a header.
/// nvrlink patch, for reading captures.
#[cfg(any(test, feature = "pcap-decode-api"))]
pub(crate) fn bad_message_len(buf: &[u8]) -> usize {
	if let Ok((body, header)) = bc_header(buf) {
		return buf.len().min(buf.len() - body.len() + header.body_len as usize);
	}
	let magic = |w: &[u8]| {
		let m = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
		m == MAGIC_HEADER || m == MAGIC_HEADER_REV
	};
	buf.windows(4)
		.skip(1)
		.position(magic)
		// Nothing yet: keep the last bytes, a header may have begun in them.
		.map_or(buf.len().saturating_sub(3).max(1).min(buf.len()), |i| i + 1)
}

/// Upper bound on a single Baichuan TCP message body. Real-world
/// messages are well under this: snapshots are ~3 MiB at 4K, XML
/// payloads are kilobytes, multi-MiB I-frames flow through the bcmedia
/// codec (a separate framing) not bc. The cap exists so a hostile peer
/// (compromised camera, on-path attacker on plain RTSP, P2P relay
/// impersonator) cannot send a header declaring `body_len = 4 GiB` and
/// drive the `tokio_util::Framed` read buffer to OOM before any payload
/// validation runs.
const MAX_BC_BODY_LEN: u32 = 8 * 1024 * 1024;

fn bc_header(buf: &[u8]) -> IResult<&[u8], BcHeader> {
	let (buf, _magic) = error_context(
		"Magic invalid",
		verify(le_u32, |x| *x == MAGIC_HEADER || *x == MAGIC_HEADER_REV),
	)(buf)?;
	let (buf, msg_id) = error_context("MsgID missing", le_u32)(buf)?;
	let (buf, body_len) = error_context(
		"BodyLen missing or exceeds cap",
		verify(le_u32, |&n| n <= MAX_BC_BODY_LEN),
	)(buf)?;
	let (buf, channel_id) = error_context("ChannelID missing", le_u8)(buf)?;
	let (buf, stream_type) = error_context("StreamType missing", le_u8)(buf)?;
	let (buf, msg_num) = error_context("MsgNum missing", le_u16)(buf)?;
	let (buf, (response_code, class)) =
		error_context("ResponseCode missing", tuple((le_u16, le_u16)))(buf)?;

	let (buf, payload_offset) = error_context(
		"Payload Offset is missing",
		cond(has_payload_offset(class), le_u32),
	)(buf)?;

	Ok((
		buf,
		BcHeader {
			body_len,
			msg_id,
			channel_id,
			stream_type,
			msg_num,
			response_code,
			class,
			payload_offset,
		},
	))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::bc::xml::*;
	use assert_matches::assert_matches;
	use env_logger::Env;

	fn init() {
		let _ = env_logger::Builder::from_env(Env::default().default_filter_or("info"))
			.is_test(true)
			.try_init();
	}

	#[test]
	fn a_setting_goes_out_as_it_came_in_and_nothing_else_keeps_its_text() {
		use bytes::BytesMut;
		let sent = "<?xml version=\"1.0\" ?>\n<body>\n<LedState>\n<state>auto</state>\n\
			<unknown a='1'> 7 </unknown>\n</LedState>\n</body>\n";
		for (msg_id, kept) in [(MSG_ID_GET_LED_STATUS, true), (MSG_ID_GET_EMAIL, false)] {
			let msg = Bc::new_from_xml(
				BcMeta {
					msg_id,
					channel_id: 0,
					msg_num: 1,
					stream_type: 0,
					response_code: 200,
					class: 0x6414,
				},
				BcXml {
					raw: Some(sent.to_owned()),
					..Default::default()
				},
			);
			let context = BcContext::new_with_encryption(EncryptionProtocol::BCEncrypt);
			let wire = msg
				.serialize(vec![], context.get_encrypted())
				.expect("serialize");
			let back = Bc::deserialize(&context, &mut BytesMut::from(&wire[..])).expect("parse");
			let BcBody::ModernMsg(ModernMsg {
				payload: Some(BcPayloads::BcXml(xml)),
				..
			}) = back.body
			else {
				panic!("expected XML");
			};
			assert_eq!(xml.raw.as_deref(), kept.then_some(sent), "{msg_id}");
			// The structs still work.
			assert_eq!(xml.led_state.unwrap().state, "auto");
		}
	}

	#[test]
	fn a_section_that_can_hold_passwords_is_kept_and_never_printed() {
		use bytes::BytesMut;
		for msg_id in [
			MSG_ID_GET_EMAIL_TASK,
			MSG_ID_GET_FTP_TASK,
			MSG_ID_GET_PUSH_TASK,
		] {
			// Also when a struct with passwords in it understands it.
			let sent = "<?xml version=\"1.0\" ?>\n<body>\n<Email>\n<smtpServer>192.0.2.9\
				</smtpServer>\n<password>hunter2</password>\n</Email>\n<EmailTask>\n\
				<enable>1</enable>\n</EmailTask>\n</body>\n";
			let meta = BcMeta {
				msg_id,
				channel_id: 0,
				msg_num: 1,
				stream_type: 0,
				response_code: 200,
				class: 0x6414,
			};
			let msg = Bc::new_from_xml(
				meta,
				BcXml {
					private: Some(PrivateXml(sent.to_owned())),
					..Default::default()
				},
			);
			let context = BcContext::new_with_encryption(EncryptionProtocol::BCEncrypt);
			let wire = msg
				.serialize(vec![], context.get_encrypted())
				.expect("serialize");
			let back = Bc::deserialize(&context, &mut BytesMut::from(&wire[..])).expect("parse");
			for m in [&msg, &back] {
				let shown = format!("{m:?} {m:#?}");
				assert!(
					!shown.contains("hunter2") && !shown.contains("192.0.2.9"),
					"{shown}"
				);
			}
			let BcBody::ModernMsg(ModernMsg {
				payload: Some(BcPayloads::BcXml(xml)),
				..
			}) = back.body
			else {
				panic!("expected XML");
			};
			assert_eq!(xml.private, Some(PrivateXml(sent.to_owned())));
			assert!(xml.raw.is_none() && xml.email.is_none());
			assert_eq!(xml.email_task.unwrap().enable, 1);
			assert!(has_passwords(msg_id) && !is_setting(msg_id));
		}
	}

	#[test]
	fn an_unreadable_message_is_reported_without_its_contents() {
		let xml = b"<body><LoginUser><userName>ann</userName><password>hunter2</pass";
		let why = BcXml::try_parse(&xml[..]).expect_err("cut short");
		let line = unparsed("Payload", 58, xml, &why);
		assert!(line.starts_with("Payload of message 58 (64 bytes)"), "{line}");
		assert!(!line.contains("hunter2") && !line.contains("ann"), "{line}");
	}

	#[test]
	fn test_bc_modern_login() {
		init();

		let sample = include_bytes!("samples/model_sample_modern_login.bin");

		let context = BcContext::new_with_encryption(EncryptionProtocol::BCEncrypt);

		let (buf, header) = bc_header(&sample[..]).unwrap();
		let (_, body) = bc_body(&context, &header, buf).unwrap();
		assert_eq!(header.msg_id, 1);
		assert_eq!(header.body_len, 145);
		assert_eq!(header.channel_id, 0);
		assert_eq!(header.stream_type, 0);
		assert_eq!(header.payload_offset, None);
		assert_eq!(header.response_code, 0xdd01);
		assert_eq!(header.class, 0x6614);
		match body {
			BcBody::ModernMsg(ModernMsg {
				payload:
					Some(BcPayloads::BcXml(BcXml {
						encryption: Some(encryption),
						..
					})),
				..
			}) => assert_eq!(encryption.nonce, "9E6D1FCB9E69846D"),
			_ => panic!(),
		}
	}

	#[test]
	// This is an 0xdd03 encryption from an Argus 2
	fn test_03_enc_login() {
		init();

		let sample = include_bytes!("samples/battery_enc.bin");

		let context = BcContext::new_with_encryption(EncryptionProtocol::BCEncrypt);

		let (buf, header) = bc_header(&sample[..]).unwrap();
		let (_, body) = bc_body(&context, &header, buf).unwrap();
		assert_eq!(header.msg_id, 1);
		assert_eq!(header.body_len, 175);
		assert_eq!(header.channel_id, 0);
		assert_eq!(header.stream_type, 0);
		assert_eq!(header.payload_offset, None);
		assert_eq!(header.response_code, 0xdd03);
		assert_eq!(header.class, 0x6614);
		match body {
			BcBody::ModernMsg(ModernMsg {
				payload:
					Some(BcPayloads::BcXml(BcXml {
						encryption: Some(encryption),
						..
					})),
				..
			}) => assert_eq!(encryption.nonce, "0-AhnEZyUg6eKrJFIWgXPF"),
			_ => panic!(),
		}
	}

	#[test]
	fn test_bc_legacy_login() {
		init();

		let sample = include_bytes!("samples/model_sample_legacy_login.bin");

		let context = BcContext::new_with_encryption(EncryptionProtocol::BCEncrypt);

		let (buf, header) = bc_header(&sample[..]).unwrap();
		let (_, body) = bc_body(&context, &header, buf).unwrap();
		assert_eq!(header.msg_id, 1);
		assert_eq!(header.body_len, 1836);
		assert_eq!(header.channel_id, 0);
		assert_eq!(header.stream_type, 0);
		assert_eq!(header.payload_offset, None);
		assert_eq!(header.response_code, 0xdc01);
		assert_eq!(header.class, 0x6514);
		match body {
			BcBody::LegacyMsg(LegacyMsg::LoginMsg { username, password }) => {
				assert_eq!(username, "21232F297A57A5A743894A0E4A801FC\0");
				assert_eq!(password, EMPTY_LEGACY_PASSWORD);
			}
			_ => panic!(),
		}
	}

	#[test]
	fn test_bc_modern_login_failed() {
		init();

		let sample = include_bytes!("samples/modern_login_failed.bin");

		let context = BcContext::new_with_encryption(EncryptionProtocol::BCEncrypt);

		let (buf, header) = bc_header(&sample[..]).unwrap();
		let (_, body) = bc_body(&context, &header, buf).unwrap();
		assert_eq!(header.msg_id, 1);
		assert_eq!(header.body_len, 0);
		assert_eq!(header.channel_id, 0);
		assert_eq!(header.stream_type, 0);
		assert_eq!(header.payload_offset, Some(0x0));
		assert_eq!(header.response_code, 0x190); // 400
		assert_eq!(header.class, 0x0000);
		match body {
			BcBody::ModernMsg(ModernMsg {
				extension: None,
				payload: None,
			}) => {}
			_ => panic!(),
		}
	}

	#[test]
	fn test_bc_modern_login_success() {
		init();

		let sample = include_bytes!("samples/modern_login_success.bin");

		let context = BcContext::new_with_encryption(EncryptionProtocol::BCEncrypt);

		let (buf, header) = bc_header(&sample[..]).unwrap();
		let (_, body) = bc_body(&context, &header, buf).unwrap();
		assert_eq!(header.msg_id, 1);
		assert_eq!(header.body_len, 2949);
		assert_eq!(header.channel_id, 0);
		assert_eq!(header.stream_type, 0);
		assert_eq!(header.payload_offset, Some(0x0));
		assert_eq!(header.response_code, 0xc8); // 200
		assert_eq!(header.class, 0x0000);

		// Previously, we were not handling payload_offset == 0 (no bin offset) correctly.
		// Test that we decoded XML and no binary.
		match body {
			BcBody::ModernMsg(ModernMsg {
				extension: None,
				payload: Some(_),
			}) => {}
			_ => panic!(),
		}
	}

	#[test]
	fn test_bc_binary_mode() {
		init();

		let sample1 = include_bytes!("samples/modern_video_start1.bin");
		let sample2 = include_bytes!("samples/modern_video_start2.bin");

		let mut context = BcContext::new_with_encryption(EncryptionProtocol::BCEncrypt);

		let msg1 = Bc::deserialize(&context, &mut BytesMut::from(&sample1[..])).unwrap();
		match msg1.body {
			BcBody::ModernMsg(ModernMsg {
				extension: Some(Extension {
					binary_data: Some(1),
					..
				}),
				payload: Some(BcPayloads::Binary(bin)),
			}) => {
				assert_eq!(bin.len(), 32);
			}
			_ => panic!(),
		}

		context.binary_on(msg1.meta.msg_id, msg1.meta.msg_num);
		let msg2 = Bc::deserialize(&context, &mut BytesMut::from(&sample2[..])).unwrap();
		match msg2.body {
			BcBody::ModernMsg(ModernMsg {
				extension: None,
				payload: Some(BcPayloads::Binary(bin)),
			}) => {
				assert_eq!(bin.len(), 30344);
			}
			_ => panic!(),
		}
	}

	#[test]
	// B800 seems to have a different header to the E1 and swann cameras
	// the stream_type and message_num do not seem to set in the official clients
	//
	// They also have extra streams
	fn test_bc_b800_externstream() {
		init();

		let sample = include_bytes!("samples/xml_externstream_b800.bin");

		let context = BcContext::new_with_encryption(EncryptionProtocol::BCEncrypt);

		let e = Bc::deserialize(&context, &mut BytesMut::from(&sample[..]));
		assert_matches!(
			e,
			Ok(Bc {
				meta:
					BcMeta {
						msg_id: 3,
						channel_id: 0x8c,
						stream_type: 0,
						response_code: 0,
						msg_num: 0,
						class: 0x6414,
					},
				body:
					BcBody::ModernMsg(ModernMsg {
						extension: None,
						payload:
							Some(BcPayloads::BcXml(BcXml {
								preview:
									Some(Preview {
										version,
										channel_id: 0,
										handle: 1024,
										stream_type,
									}),
								..
							})),
					}),
			}) if version == "1.1" && stream_type == Some("externStream".to_string())
		);
	}

	#[test]
	// B800 seems to have a different header to the E1 and swann cameras
	// the stream_type and message_num do not seem to set in the official clients
	//
	// They also have extra streams
	fn test_bc_b800_substream() {
		init();

		let sample = include_bytes!("samples/xml_substream_b800.bin");

		let context = BcContext::new_with_encryption(EncryptionProtocol::BCEncrypt);

		let e = Bc::deserialize(&context, &mut BytesMut::from(&sample[..]));
		assert_matches!(
			e,
			Ok(Bc {
				meta:
					BcMeta {
						msg_id: 3,
						channel_id: 143,
						stream_type: 0,
						response_code: 0,
						msg_num: 0,
						class: 0x6414,
					},
				body:
					BcBody::ModernMsg(ModernMsg {
						extension: None,
						payload:
							Some(BcPayloads::BcXml(BcXml {
								preview:
									Some(Preview {
										version,
										channel_id: 0,
										handle: 256,
										stream_type,
									}),
								..
							})),
					}),
			}) if version == "1.1" && stream_type == Some("subStream".to_string())
		);
	}

	#[test]
	// B800 seems to have a different header to the E1 and swann cameras
	// the stream_type and message_num do not seem to set in the official clients
	//
	// They also have extra streams
	fn test_bc_b800_mainstream() {
		init();

		let sample = include_bytes!("samples/xml_mainstream_b800.bin");

		let context = BcContext::new_with_encryption(EncryptionProtocol::BCEncrypt);

		let e = Bc::deserialize(&context, &mut BytesMut::from(&sample[..]));
		assert_matches!(
			e,
			Ok(Bc {
				meta:
					BcMeta {
						msg_id: 3,
						channel_id: 138,
						stream_type: 0,
						response_code: 0,
						msg_num: 0,
						class: 0x6414,
					},
				body:
					BcBody::ModernMsg(ModernMsg {
						extension: None,
						payload:
							Some(BcPayloads::BcXml(BcXml {
								preview:
									Some(Preview {
										version,
										channel_id: 0,
										handle: 0,
										stream_type,
									}),
								..
							})),
					}),
			}) if version == "1.1" && stream_type == Some("mainStream".to_string())
		);
	}

	/// Modern-class header with a payload that's not valid BcXml — the
	/// `BcXml::try_parse` branch in `bc_modern_msg` surfaces a parse
	/// error (Err::Error wrapped via map_err) rather than panicking.
	#[test]
	fn modern_msg_with_unparseable_payload_xml_returns_err() {
		init();
		// Hand-craft a 0x6414 (modern, has payload_offset) header with
		// 5 bytes of pure non-XML payload following.
		let payload = b"abcde";
		let mut buf = vec![];
		buf.extend_from_slice(&MAGIC_HEADER.to_le_bytes());
		buf.extend_from_slice(&1u32.to_le_bytes()); // msg_id
		buf.extend_from_slice(&(payload.len() as u32).to_le_bytes()); // body_len
		buf.push(0); // channel_id
		buf.push(0); // stream_type
		buf.extend_from_slice(&0u16.to_le_bytes()); // msg_num
		buf.extend_from_slice(&200u16.to_le_bytes()); // response_code
		buf.extend_from_slice(&0x6414u16.to_le_bytes()); // class
		buf.extend_from_slice(&0u32.to_le_bytes()); // payload_offset = 0
		buf.extend_from_slice(payload);

		let context = BcContext::new_with_encryption(EncryptionProtocol::Unencrypted);
		let e = Bc::deserialize(&context, &mut BytesMut::from(&buf[..]));
		assert!(e.is_err(), "should refuse non-XML payload");
	}

	/// Modern-class header with non-XML extension bytes — surfaces the
	/// `Extension::try_parse` Err branch (lines 122-126).
	#[test]
	fn modern_msg_with_unparseable_extension_xml_returns_err() {
		init();
		let ext = b"badext";
		let body = ext;
		let mut buf = vec![];
		buf.extend_from_slice(&MAGIC_HEADER.to_le_bytes());
		buf.extend_from_slice(&1u32.to_le_bytes());
		buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
		buf.push(0);
		buf.push(0);
		buf.extend_from_slice(&0u16.to_le_bytes());
		buf.extend_from_slice(&200u16.to_le_bytes());
		buf.extend_from_slice(&0x6414u16.to_le_bytes());
		buf.extend_from_slice(&(ext.len() as u32).to_le_bytes()); // payload_offset = ext_len
		buf.extend_from_slice(body);

		let context = BcContext::new_with_encryption(EncryptionProtocol::Unencrypted);
		let e = Bc::deserialize(&context, &mut BytesMut::from(&buf[..]));
		assert!(e.is_err(), "should refuse non-XML extension");
	}

	/// Modern message with a binary_data=1 extension and an actual
	/// binary payload — drives the `in_binary` branch in
	/// `bc_modern_msg`.
	#[test]
	fn modern_msg_binary_extension_carries_binary_payload() {
		init();

		// Build via serialize (so the extension is well-formed XML).
		let bc = Bc::new(
			BcMeta {
				msg_id: 109,
				channel_id: 0,
				stream_type: 0,
				response_code: 200,
				msg_num: 7,
				class: 0x6414,
			},
			Some(Extension {
				binary_data: Some(1),
				..Default::default()
			}),
			Some(BcPayloads::Binary(vec![0xAA, 0xBB, 0xCC, 0xDD])),
		);
		let bytes = bc
			.serialize(vec![], &EncryptionProtocol::Unencrypted)
			.unwrap();

		let context = BcContext::new_with_encryption(EncryptionProtocol::Unencrypted);
		let decoded =
			Bc::deserialize(&context, &mut BytesMut::from(bytes.as_slice())).expect("decode ok");
		match decoded.body {
			BcBody::ModernMsg(ModernMsg {
				extension: Some(Extension {
					binary_data: Some(1),
					..
				}),
				payload: Some(BcPayloads::Binary(b)),
			}) if b == vec![0xAA, 0xBB, 0xCC, 0xDD] => {}
			_ => panic!("expected binary payload"),
		}
	}

	/// Buffer containing a valid header with `body_len = 0` but a
	/// payload-bearing class (no extension, no payload) — should yield
	/// `payload: None` cleanly via the `payload_len == 0` else arm
	/// (line 217-219).
	#[test]
	fn modern_msg_zero_body_returns_no_payload() {
		init();
		let mut buf = vec![];
		buf.extend_from_slice(&MAGIC_HEADER.to_le_bytes());
		buf.extend_from_slice(&29u32.to_le_bytes()); // some msg_id
		buf.extend_from_slice(&0u32.to_le_bytes()); // body_len = 0
		buf.push(0);
		buf.push(0);
		buf.extend_from_slice(&0u16.to_le_bytes());
		buf.extend_from_slice(&200u16.to_le_bytes());
		buf.extend_from_slice(&0x6414u16.to_le_bytes());
		buf.extend_from_slice(&0u32.to_le_bytes()); // payload_offset = 0

		let context = BcContext::new_with_encryption(EncryptionProtocol::Unencrypted);
		let bc =
			Bc::deserialize(&context, &mut BytesMut::from(&buf[..])).expect("zero-body decodes");
		match bc.body {
			BcBody::ModernMsg(ModernMsg {
				extension: None,
				payload: None,
			}) => {}
			_ => panic!("expected empty ModernMsg"),
		}
	}

	#[test]
	// Hostile peer crafts a header with `body_len > MAX_BC_BODY_LEN`.
	// Pre-fix this would size a multi-GiB read buffer; now `verify`
	// rejects at the header parse step with a typed error.
	fn body_len_above_cap_rejected() {
		let mut buf = Vec::new();
		buf.extend_from_slice(&MAGIC_HEADER.to_le_bytes());
		buf.extend_from_slice(&1u32.to_le_bytes()); // msg_id
		buf.extend_from_slice(&u32::MAX.to_le_bytes()); // body_len = 4 GiB - 1
		buf.push(0); // channel_id
		buf.push(0); // stream_type
		buf.extend_from_slice(&0u16.to_le_bytes()); // msg_num
		buf.extend_from_slice(&0u16.to_le_bytes()); // response_code
		buf.extend_from_slice(&0u16.to_le_bytes()); // class
		let context = BcContext::new_with_encryption(EncryptionProtocol::Unencrypted);
		let result = Bc::deserialize(&context, &mut BytesMut::from(&buf[..]));
		assert!(
			result.is_err(),
			"body_len above MAX_BC_BODY_LEN must be rejected, got {result:?}"
		);
	}

	#[test]
	// Hostile peer crafts a modern header where `payload_offset > body_len`.
	// Pre-fix this drove a u32 underflow (debug panic / release wrap to
	// ~4 GiB) inside `bc_modern_msg`; now the validation gates the
	// subtraction.
	fn payload_offset_greater_than_body_len_rejected() {
		// class = 0x6414 carries an extension (has_payload_offset → true).
		// body_len = 10, payload_offset = 100 → 100 > 10 must reject.
		let mut buf = Vec::new();
		buf.extend_from_slice(&MAGIC_HEADER.to_le_bytes());
		buf.extend_from_slice(&26u32.to_le_bytes()); // msg_id (any modern)
		buf.extend_from_slice(&10u32.to_le_bytes()); // body_len = 10
		buf.push(0); // channel_id
		buf.push(0); // stream_type
		buf.extend_from_slice(&0u16.to_le_bytes()); // msg_num
		buf.extend_from_slice(&0u16.to_le_bytes()); // response_code
		buf.extend_from_slice(&0x6414u16.to_le_bytes()); // class with extension
		buf.extend_from_slice(&100u32.to_le_bytes()); // payload_offset = 100 > body_len
		buf.extend_from_slice(&[0u8; 10][..]); // body bytes
		let context = BcContext::new_with_encryption(EncryptionProtocol::Unencrypted);
		let result = Bc::deserialize(&context, &mut BytesMut::from(&buf[..]));
		assert!(
			result.is_err(),
			"payload_offset > body_len must reject without panic, got {result:?}"
		);
	}

	// Property test: the modern Baichuan TCP parser must absorb any byte
	// sequence the network can deliver without panicking. Camera firmware
	// drift, lossy upstreams, on-path attackers, and compromised relay
	// peers all produce unexpected bytes — every one must surface as
	// `Ok` or `Err`, never panic / never hang.
	use proptest::prelude::*;

	proptest! {
		#![proptest_config(ProptestConfig {
			cases: 1024,
			..ProptestConfig::default()
		})]

		#[test]
		fn bc_deserialize_never_panics_on_arbitrary_bytes(
			bytes in proptest::collection::vec(any::<u8>(), 0..4096),
		) {
			let context = BcContext::new_with_encryption(EncryptionProtocol::Unencrypted);
			let mut buf = BytesMut::from(&bytes[..]);
			let _ = Bc::deserialize(&context, &mut buf);
		}

		#[test]
		fn bc_deserialize_with_valid_magic_prefix_never_panics(
			use_rev in any::<bool>(),
			tail in proptest::collection::vec(any::<u8>(), 0..4096),
		) {
			// Bias toward "looks like a real header": prepend a valid
			// magic so the fuzzer walks deeper than uniform random into
			// the body / extension / payload branches.
			let magic = if use_rev { MAGIC_HEADER_REV } else { MAGIC_HEADER };
			let mut bytes = magic.to_le_bytes().to_vec();
			bytes.extend_from_slice(&tail);
			let context = BcContext::new_with_encryption(EncryptionProtocol::Unencrypted);
			let mut buf = BytesMut::from(&bytes[..]);
			let _ = Bc::deserialize(&context, &mut buf);
		}
	}

	/// nvrlink patch: a longer legacy login is read to its end, so the next message is found.
	#[test]
	fn a_long_legacy_login_leaves_the_next_message_intact() {
		let header = |msg_id: u32, body_len: u32| {
			let mut h = Vec::new();
			h.extend_from_slice(&MAGIC_HEADER.to_le_bytes());
			h.extend_from_slice(&msg_id.to_le_bytes());
			h.extend_from_slice(&body_len.to_le_bytes());
			h.extend_from_slice(&[0, 0, 1, 0]);
			h.extend_from_slice(&0u16.to_le_bytes());
			h.extend_from_slice(&0x6514u16.to_le_bytes());
			h
		};
		let mut wire = header(MSG_ID_LOGIN, 100);
		wire.extend_from_slice(&[b'a'; 32]);
		wire.extend_from_slice(&[b'b'; 32]);
		wire.extend_from_slice(&[0; 36]);
		wire.extend_from_slice(&header(93, 0));
		let context = BcContext::new_with_encryption(EncryptionProtocol::Unencrypted);
		let mut buf = BytesMut::from(&wire[..]);
		let login = Bc::deserialize(&context, &mut buf).expect("login");
		assert!(matches!(login.body, BcBody::LegacyMsg(LegacyMsg::LoginMsg { .. })));
		let next = Bc::deserialize(&context, &mut buf).expect("the next message");
		assert_eq!(next.meta.msg_id, 93);
		assert!(buf.is_empty());
	}

	/// nvrlink patch: the parser and the codec agree that any value but 0 means binary.
	#[test]
	fn any_binary_data_value_but_zero_means_binary() {
		let context = BcContext::new_with_encryption(EncryptionProtocol::Unencrypted);
		let msg = Bc::new(
			BcMeta {
				msg_id: MSG_ID_VIDEO,
				channel_id: 0,
				msg_num: 1,
				stream_type: 0,
				response_code: 200,
				class: 0x6414,
			},
			Some(Extension {
				binary_data: Some(2),
				..Default::default()
			}),
			Some(BcPayloads::Binary(vec![1, 2, 3])),
		);
		let wire = msg.serialize(vec![], context.get_encrypted()).expect("wire");
		let back = Bc::deserialize(&context, &mut BytesMut::from(&wire[..])).expect("parse");
		assert_eq!(back, msg);
	}

	/// nvrlink patch: while logging in, both halves of a message use the login's encryption.
	#[test]
	fn a_login_message_uses_one_encryption_for_both_halves() {
		let key = *b"0123456789abcdef";
		let context = BcContext::new_with_encryption(EncryptionProtocol::aes(key));
		let msg = Bc::new_from_ext_xml(
			BcMeta {
				msg_id: MSG_ID_LOGIN,
				channel_id: 0,
				msg_num: 1,
				stream_type: 0,
				response_code: 200,
				class: 0x6414,
			},
			Extension {
				user_name: Some("ann".into()),
				..Default::default()
			},
			BcXml {
				encryption: Some(Encryption {
					version: "1.1".into(),
					type_: "md5".into(),
					nonce: "AB".into(),
				}),
				..Default::default()
			},
		);
		let wire = msg
			.serialize(vec![], &EncryptionProtocol::BCEncrypt)
			.expect("wire");
		let back = Bc::deserialize(&context, &mut BytesMut::from(&wire[..])).expect("parse");
		assert_eq!(back, msg);
	}

	/// nvrlink patch: reading a capture goes on behind a message that makes no sense.
	#[test]
	fn a_bad_message_is_stepped_over() {
		let context = BcContext::new_with_encryption(EncryptionProtocol::Unencrypted);
		let meta = |msg_id| BcMeta {
			msg_id,
			channel_id: 0,
			msg_num: 1,
			stream_type: 0,
			response_code: 200,
			class: 0x6414,
		};
		let good = Bc::new_from_meta(meta(93))
			.serialize(vec![], context.get_encrypted())
			.expect("wire");
		let bad = Bc::new(
			meta(MSG_ID_GET_EMAIL),
			None,
			Some(BcPayloads::Binary(b"<not xml".to_vec())),
		)
		.serialize(vec![], context.get_encrypted())
		.expect("wire");
		for junk in [bad, vec![7; 5]] {
			let mut buf = BytesMut::from(&[&junk[..], &good[..]].concat()[..]);
			Bc::deserialize(&context, &mut buf).expect_err("bad");
			let skip = bad_message_len(&buf);
			assert_eq!(skip, junk.len());
			buf.advance(skip);
			assert_eq!(Bc::deserialize(&context, &mut buf).expect("good").meta.msg_id, 93);
		}
		assert_eq!(bad_message_len(&[7]), 1);
		assert_eq!(bad_message_len(&[7; 10]), 7);
	}
}
