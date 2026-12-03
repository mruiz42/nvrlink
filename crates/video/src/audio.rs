//! Camera audio: AAC (ADTS framed, as Reolink cameras send it) through FFmpeg, and the
//! DVI-4 / IMA ADPCM some older cameras send, decoded here. Output is interleaved f32.
//! Also the ADPCM encoder for talking through a camera's speaker.

use crate::{Error, INIT, ff};

/// Audio codec of a camera stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioCodec {
    Aac,
    /// DVI-4 / IMA ADPCM, 8 kHz mono: each packet is a 4-byte predictor state, then one
    /// block of 4-bit samples.
    Adpcm,
}

/// Decoded audio: interleaved samples in -1..1.
#[derive(Debug, Default, PartialEq)]
pub struct Pcm {
    pub rate: u32,
    pub channels: u16,
    pub samples: Vec<f32>,
}

pub struct AudioDecoder {
    codec: AudioCodec,
    aac: Option<(ff::decoder::Audio, ff::frame::Audio)>,
}

// SAFETY: used from one thread at a time (moved, never shared), like `Decoder`.
unsafe impl Send for AudioDecoder {}

impl AudioDecoder {
    pub fn new(codec: AudioCodec) -> Result<Self, Error> {
        let aac = match codec {
            AudioCodec::Aac => {
                INIT.call_once(|| {
                    let _ = ff::init();
                });
                let c = ff::decoder::find(ff::codec::Id::AAC).ok_or(Error::NoAudioDecoder)?;
                let dec = ff::codec::Context::new_with_codec(c).decoder().audio()?;
                Some((dec, ff::frame::Audio::empty()))
            }
            AudioCodec::Adpcm => None,
        };
        Ok(Self { codec, aac })
    }

    pub fn codec(&self) -> AudioCodec {
        self.codec
    }

    /// Decode one packet as it came from the camera.
    pub fn decode(&mut self, data: &[u8]) -> Result<Pcm, Error> {
        match &mut self.aac {
            None => Ok(decode_adpcm(data)),
            Some((dec, frame)) => {
                let mut out = Pcm::default();
                // A packet can hold several ADTS frames; the decoder takes one at a time.
                for f in adts_frames(data) {
                    dec.send_packet(&ff::Packet::copy(f))?;
                    while dec.receive_frame(frame).is_ok() {
                        out.rate = frame.rate();
                        out.channels = frame.channels().max(1);
                        append_frame(frame, &mut out.samples);
                    }
                }
                Ok(out)
            }
        }
    }
}

/// Split a buffer into its ADTS frames (header length field); anything left that doesn't
/// look like a frame is passed on whole.
pub(crate) fn adts_frames(mut data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    while data.len() >= 7 && data[0] == 0xFF && data[1] & 0xF0 == 0xF0 {
        let len = (usize::from(data[3] & 0x03) << 11)
            | (usize::from(data[4]) << 3)
            | (usize::from(data[5]) >> 5);
        if len < 7 || len > data.len() {
            break;
        }
        out.push(&data[..len]);
        data = &data[len..];
    }
    if !data.is_empty() {
        out.push(data);
    }
    out
}

/// Append a decoded frame as interleaved f32, whatever sample layout FFmpeg chose.
fn append_frame(frame: &ff::frame::Audio, out: &mut Vec<f32>) {
    use ff::format::Sample as S;
    use ff::format::sample::Type;
    let n = frame.samples();
    let ch = usize::from(frame.channels().max(1));
    let read = |bytes: &[u8], i: usize, kind: S| -> f32 {
        match kind {
            S::F32(_) => f32::from_ne_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap()),
            S::I16(_) => {
                f32::from(i16::from_ne_bytes(
                    bytes[i * 2..i * 2 + 2].try_into().unwrap(),
                )) / 32768.0
            }
            S::I32(_) => {
                i32::from_ne_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap()) as f32
                    / 2_147_483_648.0
            }
            _ => 0.0,
        }
    };
    let kind = frame.format();
    if !matches!(kind, S::F32(_) | S::I16(_) | S::I32(_)) {
        return;
    }
    out.reserve(n * ch);
    match kind {
        S::F32(Type::Planar) | S::I16(Type::Planar) | S::I32(Type::Planar) => {
            for i in 0..n {
                for c in 0..ch {
                    out.push(read(frame.data(c), i, kind));
                }
            }
        }
        _ => {
            let bytes = frame.data(0);
            for i in 0..n * ch {
                out.push(read(bytes, i, kind));
            }
        }
    }
}

const ADPCM_RATE: u32 = 8_000;

const STEPS: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];
const INDEX_STEP: [i32; 8] = [-1, -1, -1, -1, 2, 4, 6, 8];

/// One DVI-4 / IMA ADPCM block: predictor (i16 LE), step index, a reserved byte, then
/// two samples per byte, low nibble first.
fn decode_adpcm(data: &[u8]) -> Pcm {
    let mut pcm = Pcm {
        rate: ADPCM_RATE,
        channels: 1,
        samples: Vec::new(),
    };
    if data.len() < 4 {
        return pcm;
    }
    let mut pred = i32::from(i16::from_le_bytes([data[0], data[1]]));
    let mut index = i32::from(data[2]).clamp(0, 88);
    pcm.samples.reserve((data.len() - 4) * 2);
    for &byte in &data[4..] {
        for nibble in [byte & 0x0F, byte >> 4] {
            let n = i32::from(nibble);
            let step = STEPS[index as usize];
            let mut diff = step >> 3;
            if n & 4 != 0 {
                diff += step;
            }
            if n & 2 != 0 {
                diff += step >> 1;
            }
            if n & 1 != 0 {
                diff += step >> 2;
            }
            pred = if n & 8 != 0 { pred - diff } else { pred + diff }.clamp(-32768, 32767);
            index = (index + INDEX_STEP[(n & 7) as usize]).clamp(0, 88);
            pcm.samples.push(pred as f32 / 32768.0);
        }
    }
    pcm
}

/// Whether the talk encoder packs the first of each pair of samples in the high nibble.
///
/// Sources disagree: RFC 3551 DVI4 says high first; IMA (WAV), GStreamer's encoder (which
/// neolink talks with) and this crate's decoder of camera audio use low first, and one
/// client reports a camera that wanted high first. Live check (2026-12-03, E1 Pro,
/// firmware v3.1, probe tone both ways): high first sounded clean, low first scratchy.
/// This is the one place to change it.
pub const ADPCM_HIGH_NIBBLE_FIRST: bool = true;

/// DVI-4 / IMA ADPCM encoder for talking through a camera's speaker. Its state carries
/// from block to block, so consecutive blocks join without a click.
#[derive(Clone, Debug, Default)]
pub struct AdpcmEncoder {
    pred: i32,
    index: i32,
}

impl AdpcmEncoder {
    /// One block in the layout [`AudioDecoder`] reads: the predictor (i16 LE) and step
    /// index the block starts from, a zero byte, then two samples per byte in the order
    /// [`ADPCM_HIGH_NIBBLE_FIRST`] sets. An odd count repeats its last sample to fill the
    /// final byte.
    pub fn encode_block(&mut self, pcm: &[i16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + pcm.len().div_ceil(2));
        // `pred` stays within i16 and `index` within 0..=88 (both clamped below).
        out.extend_from_slice(&(self.pred as i16).to_le_bytes());
        out.push(self.index as u8);
        out.push(0);
        for pair in pcm.chunks(2) {
            let first = self.nibble(pair[0]);
            let second = self.nibble(pair.get(1).copied().unwrap_or(pair[0]));
            out.push(if ADPCM_HIGH_NIBBLE_FIRST {
                (first << 4) | second
            } else {
                (second << 4) | first
            });
        }
        out
    }

    /// Encode one sample and step the state exactly as the decoder will.
    fn nibble(&mut self, sample: i16) -> u8 {
        let step = STEPS[self.index as usize];
        let mut diff = i32::from(sample) - self.pred;
        let mut n = 0u8;
        if diff < 0 {
            n = 8;
            diff = -diff;
        }
        let mut delta = step >> 3;
        if diff >= step {
            n |= 4;
            diff -= step;
            delta += step;
        }
        if diff >= step >> 1 {
            n |= 2;
            diff -= step >> 1;
            delta += step >> 1;
        }
        if diff >= step >> 2 {
            n |= 1;
            delta += step >> 2;
        }
        self.pred = if n & 8 != 0 {
            self.pred - delta
        } else {
            self.pred + delta
        }
        .clamp(-32768, 32767);
        self.index = (self.index + INDEX_STEP[usize::from(n & 7)]).clamp(0, 88);
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ADTS header for a frame of `len` bytes (AAC-LC, 16 kHz, mono).
    fn adts(len: usize) -> Vec<u8> {
        let mut f = vec![
            0xFF,
            0xF1,
            0x60,
            0x40 | ((len >> 11) & 0x03) as u8,
            ((len >> 3) & 0xFF) as u8,
            (((len & 7) << 5) | 0x1F) as u8,
            0xFC,
        ];
        f.resize(len, 0);
        f
    }

    #[test]
    fn splits_adts_frames() {
        let mut buf = adts(20);
        buf.extend(adts(33));
        let frames = adts_frames(&buf);
        assert_eq!(frames.iter().map(|f| f.len()).collect::<Vec<_>>(), [20, 33]);
        // Not ADTS: passed on as it is.
        assert_eq!(adts_frames(&[1, 2, 3]), vec![&[1u8, 2, 3][..]]);
        // A length running past the end: passed on whole rather than cut.
        let mut short = adts(40);
        short.truncate(25);
        assert_eq!(adts_frames(&short).len(), 1);
    }

    #[test]
    fn adpcm_follows_the_standard_steps() {
        // Predictor 0, index 0; nibbles 7 then 7 (low first), then 8 | 7 then 0.
        let pcm = decode_adpcm(&[0, 0, 0, 0, 0x77, 0x0F]);
        assert_eq!((pcm.rate, pcm.channels), (8_000, 1));
        let ints: Vec<i32> = pcm.samples.iter().map(|s| (s * 32768.0) as i32).collect();
        // Step 7: diff = 0 + 7 + 3 + 1 = 11 → 11, index 8 (step 16): 16/8 + 16 + 8 + 4 = 30
        // → 41, index 16 (step 34): nibble 15 = -(4 + 34 + 17 + 8) → -22, index 24 (step
        // 73): nibble 0 adds 73 / 8 = 9 → -13.
        assert_eq!(ints, [11, 41, -22, -13]);
        assert!(decode_adpcm(&[1, 2]).samples.is_empty());
    }

    /// A sine at `level` of full scale, as i16, starting at sample `from`.
    fn sine(from: usize, n: usize, rate: f32, level: f32) -> Vec<i16> {
        (from..from + n)
            .map(|i| {
                ((i as f32 * 440.0 / rate * std::f32::consts::TAU).sin() * level * 32767.0) as i16
            })
            .collect()
    }

    /// Decode a block whatever the nibble order: the decoder reads cameras' audio, low
    /// nibble first.
    fn decode_ours(block: &[u8]) -> Vec<i32> {
        let mut b = block.to_vec();
        if ADPCM_HIGH_NIBBLE_FIRST {
            for byte in &mut b[4..] {
                *byte = byte.rotate_left(4);
            }
        }
        decode_adpcm(&b)
            .samples
            .iter()
            .map(|s| (s * 32768.0) as i32)
            .collect()
    }

    #[test]
    fn adpcm_encoder_round_trips_through_the_decoder() {
        let mut enc = AdpcmEncoder::default();
        let per_block = 1024;
        let mut worst = 0i32;
        for b in 0..4 {
            let pcm = sine(b * per_block, per_block, 16_000.0, 0.2);
            let block = enc.encode_block(&pcm);
            // 4 header bytes, then two samples per byte.
            assert_eq!(block.len(), 4 + per_block / 2);
            let out = decode_ours(&block);
            assert_eq!(out.len(), per_block);
            if b > 0 {
                // After the first block's attack: close to what went in.
                for (o, i) in out.iter().zip(&pcm) {
                    worst = worst.max((o - i32::from(*i)).abs());
                }
            }
        }
        assert!(worst < 800, "worst error {worst}");
    }

    #[test]
    fn adpcm_encoder_carries_its_state_into_the_next_header() {
        let mut enc = AdpcmEncoder::default();
        let first = enc.encode_block(&sine(0, 64, 8_000.0, 0.5));
        let last = *decode_ours(&first).last().unwrap();
        let second = enc.encode_block(&[0; 8]);
        // The next block starts from where the decoder ended.
        assert_eq!(i32::from(i16::from_le_bytes([second[0], second[1]])), last);
        assert!(second[2] <= 88);
        assert_eq!(second[3], 0);
    }

    #[test]
    fn adpcm_encoder_handles_odd_lengths_and_extremes() {
        let mut enc = AdpcmEncoder::default();
        assert_eq!(enc.encode_block(&[]).len(), 4);
        // An odd count fills the last byte with the last sample again.
        assert_eq!(enc.encode_block(&[1, 2, 3]).len(), 4 + 2);
        // Full-scale square waves clamp, never overflow.
        let square: Vec<i16> = (0..512)
            .map(|i| if i / 8 % 2 == 0 { i16::MAX } else { i16::MIN })
            .collect();
        let out = decode_ours(&enc.encode_block(&square));
        assert!(out.iter().all(|s| (-32768..=32767).contains(s)));
    }

    #[test]
    fn decodes_aac_silence() {
        // 0.3 s of AAC-LC 16 kHz mono silence in ADTS frames, as FFmpeg's encoder writes
        // it (`ffmpeg -f lavfi -i anullsrc=r=16000:cl=mono -t 0.3 -c:a aac -f adts`).
        const CLIP: [u8; 81] = [
            0xff, 0xf1, 0x60, 0x40, 0x03, 0x5f, 0xfc, 0xdc, 0x00, 0x4c, 0x61, 0x76, 0x63, 0x36,
            0x33, 0x2e, 0x31, 0x2e, 0x31, 0x30, 0x32, 0x00, 0x02, 0x30, 0x40, 0x0e, 0xff, 0xf1,
            0x60, 0x40, 0x01, 0x7f, 0xfc, 0x01, 0x18, 0x20, 0x07, 0xff, 0xf1, 0x60, 0x40, 0x01,
            0x7f, 0xfc, 0x01, 0x18, 0x20, 0x07, 0xff, 0xf1, 0x60, 0x40, 0x01, 0x7f, 0xfc, 0x01,
            0x18, 0x20, 0x07, 0xff, 0xf1, 0x60, 0x40, 0x01, 0x7f, 0xfc, 0x01, 0x18, 0x20, 0x07,
            0xff, 0xf1, 0x60, 0x40, 0x01, 0x7f, 0xfc, 0x01, 0x18, 0x20, 0x07,
        ];
        let Ok(mut d) = AudioDecoder::new(AudioCodec::Aac) else {
            // FFmpeg built without AAC. Never silently: CI (NVRLINK_REQUIRE_FFMPEG=1) fails.
            let why = "FFmpeg has no AAC decoder";
            if std::env::var_os("NVRLINK_REQUIRE_FFMPEG").is_some_and(|v| v == "1") {
                panic!("{why} (NVRLINK_REQUIRE_FFMPEG=1)");
            }
            use std::io::Write as _;
            let _ = writeln!(std::io::stderr(), "SKIPPED decodes_aac_silence: {why}");
            return;
        };
        let pcm = d.decode(&CLIP).expect("decode");
        assert_eq!((pcm.rate, pcm.channels), (16_000, 1));
        assert!(pcm.samples.len() >= 1024 && pcm.samples.len() % 1024 == 0);
        assert!(pcm.samples.iter().all(|s| s.abs() < 1e-3));
    }
}
