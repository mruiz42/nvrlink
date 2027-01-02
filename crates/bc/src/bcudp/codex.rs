//! Handles sending and recieving messages as complete packets
//!
//! BcUdpCodex is used with a `[tokio_util::codec::Framed]` to form complete packets
//!
use crate::bcudp::model::*;
use crate::{Error, Result};
use bytes::BytesMut;
use tokio_util::codec::{Decoder, Encoder};

pub(crate) struct BcUdpCodex {}

impl BcUdpCodex {
	pub(crate) fn new() -> Self {
		Self {}
	}
}

impl Encoder<BcUdp> for BcUdpCodex {
	type Error = Error;

	fn encode(&mut self, item: BcUdp, dst: &mut BytesMut) -> Result<()> {
		log::trace!("Encoding: {item:?}");
		let buf: Vec<u8> = Default::default();
		let buf = item.serialize(buf)?;
		dst.extend_from_slice(buf.as_slice());
		log::trace!("  Encoding: Done: {}", buf.len());
		Ok(())
	}
}

impl Decoder for BcUdpCodex {
	type Item = BcUdp;
	type Error = Error;

	/// What `UdpFramed` calls, with one datagram in `src`.
	///
	/// nvrlink patch: anyone can send us a datagram, so one that makes no sense is dropped.
	/// As an error it ended the discovery or the connection, and stayed in the buffer.
	fn decode_eof(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>> {
		let got = self.decode(src).unwrap_or_else(|e| {
			log::debug!("Dropping a datagram that makes no sense: {e}");
			None
		});
		if got.is_none() {
			src.clear();
		}
		Ok(got)
	}

	fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>> {
		log::trace!("Decoding:");
		if src.is_empty() {
			return Ok(None);
		}
		match BcUdp::deserialize(src) {
			Ok(bc) => {
				log::trace!("   Decoding: Ok");
				Ok(Some(bc))
			}
			Err(Error::NomIncomplete(_)) => {
				log::trace!("   Decoding: Incomplete: {:0X?}", src);
				Ok(None)
			}
			Err(e) => {
				log::trace!("   Decoding: Err");
				Err(e)
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::bcudp::model::{UdpAck, UdpData, UdpDiscovery};
	use crate::bcudp::xml::{C2dDisc, D2cDisc, PortList, R2cDisc, UdpXml};
	use bytes::BytesMut;
	use tokio_util::codec::{Decoder, Encoder};

	fn disc(payload: UdpXml) -> BcUdp {
		BcUdp::Discovery(UdpDiscovery { tid: 42, payload })
	}

	#[test]
	fn encode_writes_bytes() {
		let mut codec = BcUdpCodex::new();
		let mut buf = BytesMut::new();
		codec
			.encode(BcUdp::Ack(UdpAck::empty(7)), &mut buf)
			.expect("encode");
		assert!(!buf.is_empty());
	}

	#[test]
	fn encode_then_decode_roundtrips_ack() {
		let mut codec = BcUdpCodex::new();
		let mut buf = BytesMut::new();
		codec
			.encode(BcUdp::Ack(UdpAck::empty(7)), &mut buf)
			.expect("encode");
		let out = codec.decode(&mut buf).expect("decode ok").expect("some");
		match out {
			BcUdp::Ack(a) => assert_eq!(a.connection_id, 7),
			other => panic!("expected Ack, got {other:?}"),
		}
	}

	#[test]
	fn encode_then_decode_roundtrips_data() {
		let mut codec = BcUdpCodex::new();
		let mut buf = BytesMut::new();
		codec
			.encode(
				BcUdp::Data(UdpData {
					connection_id: 1,
					packet_id: 2,
					payload: vec![9u8; 4],
				}),
				&mut buf,
			)
			.expect("encode");
		let out = codec.decode(&mut buf).expect("decode ok").expect("some");
		assert!(matches!(out, BcUdp::Data(_)));
	}

	#[test]
	fn decode_empty_buffer_returns_none() {
		let mut codec = BcUdpCodex::new();
		let mut buf = BytesMut::new();
		let out = codec.decode(&mut buf).expect("decode ok");
		assert!(out.is_none(), "empty buf must return None");
	}

	#[test]
	fn decode_incomplete_returns_none() {
		let mut codec = BcUdpCodex::new();
		// Valid Ack magic but truncated body.
		let mut buf = BytesMut::new();
		buf.extend_from_slice(&0x2a87cf20u32.to_le_bytes());
		buf.extend_from_slice(&[0u8; 4]);
		let out = codec.decode(&mut buf).expect("decode ok");
		assert!(out.is_none());
	}

	#[test]
	fn decode_bad_magic_bubbles_error() {
		let mut codec = BcUdpCodex::new();
		let mut buf = BytesMut::from(&0xdeadbeefu32.to_le_bytes()[..]);
		let result = codec.decode(&mut buf);
		assert!(result.is_err(), "bad magic must surface an Err");
	}

	#[test]
	fn decode_r2c_disc_is_a_goodbye_from_the_relay() {
		let mut codec = BcUdpCodex::new();
		let mut buf = BytesMut::new();
		codec
			.encode(disc(UdpXml::R2cDisc(R2cDisc { sid: 12 })), &mut buf)
			.expect("encode");
		let got = codec.decode(&mut buf).expect("decode ok").expect("some");
		assert!(matches!(got.goodbye(), Some(Error::RelayTerminate)));
	}

	#[test]
	fn decode_d2c_disc_is_a_goodbye_from_the_camera() {
		let mut codec = BcUdpCodex::new();
		let mut buf = BytesMut::new();
		codec
			.encode(disc(UdpXml::D2cDisc(D2cDisc { cid: 1, did: 2 })), &mut buf)
			.expect("encode");
		let got = codec.decode(&mut buf).expect("decode ok").expect("some");
		assert!(matches!(got.goodbye(), Some(Error::CameraTerminate)));
	}

	#[test]
	fn decode_c2d_disc_goes_through_ok_arm() {
		// C2dDisc is Discovery but neither R2cDisc nor D2cDisc, so it
		// takes the Ok(bc) arm of the decoder match.
		let mut codec = BcUdpCodex::new();
		let mut buf = BytesMut::new();
		codec
			.encode(disc(UdpXml::C2dDisc(C2dDisc { cid: 1, did: 2 })), &mut buf)
			.expect("encode");
		let out = codec.decode(&mut buf).expect("decode ok").expect("some");
		match out {
			BcUdp::Discovery(d) => {
				assert!(matches!(d.payload, UdpXml::C2dDisc(_)));
			}
			other => panic!("expected Discovery, got {other:?}"),
		}
	}

	#[test]
	fn decode_c2d_s_takes_ok_arm() {
		// Another plain-Discovery variant for the generic Ok-arm.
		let mut codec = BcUdpCodex::new();
		let mut buf = BytesMut::new();
		codec
			.encode(
				disc(UdpXml::C2dS(crate::bcudp::xml::C2dS {
					to: PortList { port: 3000 },
				})),
				&mut buf,
			)
			.expect("encode");
		let out = codec.decode(&mut buf).expect("decode ok").expect("some");
		assert!(matches!(out, BcUdp::Discovery(_)));
	}

	/// nvrlink patch: what `UdpFramed` calls for every datagram.
	#[test]
	fn an_unreadable_datagram_is_dropped_whole() {
		let mut codec = BcUdpCodex::new();
		let mut ack = BytesMut::new();
		codec
			.encode(BcUdp::Ack(UdpAck::empty(7)), &mut ack)
			.expect("encode");
		let mut bad_crc = BytesMut::new();
		codec
			.encode(disc(UdpXml::C2dDisc(C2dDisc { cid: 1, did: 2 })), &mut bad_crc)
			.expect("encode");
		let last = bad_crc.len() - 1;
		bad_crc[last] ^= 0xff;
		let mut behind = ack.clone();
		behind.extend_from_slice(b"junk");
		for (name, junk) in [
			("magic", BytesMut::from(&b"not a Reolink packet"[..])),
			("crc", bad_crc),
			("cut short", BytesMut::from(&ack[..8])),
		] {
			let mut buf = junk;
			let got = codec.decode_eof(&mut buf);
			assert!(matches!(got, Ok(None)), "{name}: {got:?}");
			assert!(buf.is_empty(), "{name}: nothing is left for the next one");
		}
		// A good packet still comes out, also with junk behind it.
		assert!(matches!(codec.decode_eof(&mut behind), Ok(Some(BcUdp::Ack(_)))));
		assert!(matches!(codec.decode_eof(&mut behind), Ok(None)));
	}
}
