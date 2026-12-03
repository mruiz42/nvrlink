//! Writing camera packets to an MP4 file as they are (no re-encoding).
//!
//! Video comes in as Annex-B access units (H.264 or HEVC, exactly as a camera sends them)
//! with a time in ms; audio as the camera's AAC ADTS packets, which carry no time of their
//! own and are timed by counting samples from the video time at which sound starts.
//!
//! Cameras that send DVI-4 / IMA ADPCM instead get their sound decoded to 16-bit PCM and
//! written as an `ipcm` track: MP4 has no IMA ADPCM that players open, and 8 kHz mono PCM
//! is only 16 KB/s.

use std::path::Path;

use ff::ffi;

use crate::{AudioCodec, AudioDecoder, Codec, Decoder, Error, HwMode, ff};

/// Audio later than this past where the sample count puts it is re-timed (a gap).
const AUDIO_SLIP_MS: i64 = 500;
/// How much video to hold back waiting for the first audio (which sets up the sound
/// track) before giving up on sound. Public so a caller holding sound back (the ADPCM
/// rate) can hand it over in time.
pub const AUDIO_WAIT_MS: i64 = 2000;

/// AAC set-up taken from an ADTS header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AacConfig {
    /// MPEG-4 AudioSpecificConfig.
    pub asc: [u8; 2],
    pub rate: u32,
    pub channels: u8,
}

const ADTS_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

impl AacConfig {
    /// From the header of an ADTS frame.
    pub fn from_adts(h: &[u8]) -> Option<Self> {
        if h.len() < 7 || h[0] != 0xFF || h[1] & 0xF0 != 0xF0 {
            return None;
        }
        let object = ((h[2] >> 6) & 3) + 1;
        let rate_index = (h[2] >> 2) & 0x0F;
        let channels = ((h[2] & 1) << 2) | (h[3] >> 6);
        let rate = *ADTS_RATES.get(usize::from(rate_index))?;
        if channels == 0 {
            return None;
        }
        Some(Self {
            asc: [
                (object << 3) | (rate_index >> 1),
                ((rate_index & 1) << 7) | (channels << 3),
            ],
            rate,
            channels,
        })
    }
}

/// The sound track's format, set by the first audio frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioTrack {
    Aac(AacConfig),
    /// Signed 16-bit little-endian PCM (decoded camera ADPCM).
    Pcm {
        rate: u32,
        channels: u16,
    },
}

impl AudioTrack {
    fn rate(self) -> u32 {
        match self {
            Self::Aac(c) => c.rate,
            Self::Pcm { rate, .. } => rate,
        }
    }

    /// Same codec (an AAC config change mid-clip keeps the first one, as players do).
    fn same_kind(self, other: Self) -> bool {
        std::mem::discriminant(&self) == std::mem::discriminant(&other)
    }
}

/// The raw AAC payload of an ADTS frame (header removed), if it is one.
pub fn adts_payload(frame: &[u8]) -> Option<&[u8]> {
    if frame.len() < 7 || frame[0] != 0xFF || frame[1] & 0xF0 != 0xF0 {
        return None;
    }
    let header = if frame[1] & 1 == 1 { 7 } else { 9 };
    let len = (usize::from(frame[3] & 0x03) << 11)
        | (usize::from(frame[4]) << 3)
        | (usize::from(frame[5]) >> 5);
    (len > header && len <= frame.len()).then(|| &frame[header..len])
}

/// The parameter sets (SPS/PPS, plus VPS for HEVC) of an Annex-B access unit, still in
/// Annex-B form: what the muxer needs as the codec set-up.
pub fn parameter_sets(codec: Codec, au: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nal_units(au) {
        let Some(&first) = nal.first() else { continue };
        let keep = match codec {
            Codec::H264 => matches!(first & 0x1F, 7 | 8),
            Codec::Hevc => matches!((first >> 1) & 0x3F, 32..=34),
        };
        if keep {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
    }
    out
}

/// NAL units of an Annex-B buffer (without their start codes).
fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (n, &s) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(data.len(), |&next| next - 3);
        // A 4-byte start code leaves a zero at the end of the previous unit.
        while end > s && data[end - 1] == 0 && n + 1 < starts.len() {
            end -= 1;
        }
        out.push(&data[s..end]);
    }
    out
}

/// An MP4 being written. Nothing is written until the first video key frame;
/// [`Mp4Writer::finish`] completes the file (dropping it without that leaves it unusable).
pub struct Mp4Writer {
    out: ff::format::context::Output,
    codec: Codec,
    with_audio: bool,
    started: bool,
    video_tb: ff::Rational,
    audio_tb: Option<ff::Rational>,
    last_video_ms: Option<i64>,
    /// First video time: the file starts at 0 there.
    origin_ms: Option<i64>,
    /// Audio: format from the first frame, and the next frame's time in samples.
    track: Option<AudioTrack>,
    next_sample: Option<i64>,
    frames: u64,
    /// Video held until the tracks are set up: (data, key, ms).
    pending: Vec<(Vec<u8>, bool, i64)>,
}

impl Mp4Writer {
    /// Create `path` for `codec` video, with a sound track if `audio` (AAC as sent, or
    /// ADPCM as PCM: whichever arrives first).
    pub fn create(path: &Path, codec: Codec, audio: bool) -> Result<Self, Error> {
        crate::INIT.call_once(|| {
            let _ = ff::init();
            ff::util::log::set_level(ff::util::log::Level::Error);
        });
        let out = ff::format::output_as(path, "mp4")?;
        Ok(Self {
            out,
            codec,
            with_audio: audio,
            started: false,
            video_tb: ff::Rational(1, 1000),
            audio_tb: None,
            last_video_ms: None,
            origin_ms: None,
            track: None,
            next_sample: None,
            frames: 0,
            pending: Vec::new(),
        })
    }

    /// Video frames written so far.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Set up the tracks from the first key frame (and the sound format, if known yet).
    fn start(&mut self, key_au: &[u8]) -> Result<(), Error> {
        let (w, h) = picture_size(self.codec, key_au)?;
        let sets = parameter_sets(self.codec, key_au);
        {
            let mut st = self.out.add_stream(ff::codec::Id::None)?;
            st.set_time_base(ff::Rational(1, 1000));
            let mut par = ff::codec::Parameters::new();
            unsafe {
                let p = par.as_mut_ptr();
                (*p).codec_type = ffi::AVMediaType::AVMEDIA_TYPE_VIDEO;
                (*p).codec_id = match self.codec {
                    Codec::H264 => ffi::AVCodecID::AV_CODEC_ID_H264,
                    Codec::Hevc => ffi::AVCodecID::AV_CODEC_ID_HEVC,
                };
                (*p).width = w as i32;
                (*p).height = h as i32;
                if self.codec == Codec::Hevc {
                    // "hvc1" so QuickTime opens it.
                    (*p).codec_tag = u32::from_le_bytes(*b"hvc1");
                }
                set_extradata(p, &sets);
            }
            st.set_parameters(par);
        }
        if self.with_audio
            && let Some(track) = self.track
        {
            let mut st = self.out.add_stream(ff::codec::Id::None)?;
            st.set_time_base(ff::Rational(1, track.rate() as i32));
            let mut par = ff::codec::Parameters::new();
            unsafe {
                let p = par.as_mut_ptr();
                (*p).codec_type = ffi::AVMediaType::AVMEDIA_TYPE_AUDIO;
                (*p).sample_rate = track.rate() as i32;
                match track {
                    AudioTrack::Aac(cfg) => {
                        (*p).codec_id = ffi::AVCodecID::AV_CODEC_ID_AAC;
                        (*p).frame_size = 1024;
                        ffi::av_channel_layout_default(
                            &mut (*p).ch_layout,
                            i32::from(cfg.channels),
                        );
                        set_extradata(p, &cfg.asc);
                    }
                    AudioTrack::Pcm { rate, channels } => {
                        // The mp4 muxer writes this as an `ipcm` track.
                        (*p).codec_id = ffi::AVCodecID::AV_CODEC_ID_PCM_S16LE;
                        (*p).bits_per_coded_sample = 16;
                        (*p).block_align = 2 * i32::from(channels);
                        (*p).bit_rate = i64::from(rate) * 16 * i64::from(channels);
                        ffi::av_channel_layout_default(&mut (*p).ch_layout, i32::from(channels));
                    }
                }
            }
            st.set_parameters(par);
        } else {
            self.with_audio = false;
        }
        self.out.write_header()?;
        self.video_tb = self.out.stream(0).map_or(self.video_tb, |s| s.time_base());
        if self.with_audio {
            self.audio_tb = self.out.stream(1).map(|s| s.time_base());
        }
        self.started = true;
        Ok(())
    }

    /// Add a video access unit at `ms` (any time base in ms; the file starts at the first
    /// key frame). Frames before the first key frame are dropped. With audio, video is held
    /// briefly until the first audio frame arrives, which sets up the sound track.
    pub fn video(&mut self, au: &[u8], key: bool, ms: i64) -> Result<(), Error> {
        if !self.started {
            if self.pending.is_empty() && !key {
                return Ok(());
            }
            self.pending.push((au.to_vec(), key, ms));
            let waited = ms - self.pending[0].2;
            if !self.with_audio || self.track.is_some() || waited >= AUDIO_WAIT_MS {
                self.begin()?;
            }
            return Ok(());
        }
        self.write_video(au, key, ms)
    }

    /// Set up the tracks and write the held video.
    fn begin(&mut self) -> Result<(), Error> {
        let pending = std::mem::take(&mut self.pending);
        let Some((first, _, ms)) = pending.first() else {
            return Ok(());
        };
        self.start(first)?;
        self.origin_ms = Some(*ms);
        for (au, key, ms) in &pending {
            self.write_video(au, *key, *ms)?;
        }
        Ok(())
    }

    fn write_video(&mut self, au: &[u8], key: bool, ms: i64) -> Result<(), Error> {
        let origin = self.origin_ms.unwrap_or(ms);
        // Times must rise: a repeated or earlier stamp moves just past the last one.
        let mut t = (ms - origin).max(0);
        if let Some(last) = self.last_video_ms
            && t <= last
        {
            t = last + 1;
        }
        self.last_video_ms = Some(t);
        let mut pkt = ff::Packet::copy(au);
        pkt.set_stream(0);
        pkt.set_pts(Some(t));
        pkt.set_dts(Some(t));
        if key {
            pkt.set_flags(ff::packet::Flags::KEY);
        }
        pkt.rescale_ts(ff::Rational(1, 1000), self.video_tb);
        pkt.write_interleaved(&mut self.out)?;
        self.frames += 1;
        Ok(())
    }

    /// Add camera AAC (one or more ADTS frames). `near_ms` is the time of the latest video
    /// frame: audio is timed by its sample count, re-anchored there after a gap.
    pub fn audio(&mut self, adts: &[u8], near_ms: i64) -> Result<(), Error> {
        if !self.with_audio {
            return Ok(());
        }
        for frame in crate::audio::adts_frames(adts) {
            let (Some(payload), Some(cfg)) = (adts_payload(frame), AacConfig::from_adts(frame))
            else {
                continue;
            };
            self.put_audio(AudioTrack::Aac(cfg), payload, 1024, near_ms)?;
        }
        Ok(())
    }

    /// Add one camera ADPCM block (DVI-4 / IMA: predictor state, then 4-bit samples),
    /// written as 16-bit PCM at `rate` Hz. The block itself doesn't say its rate (cameras
    /// send 8 or 16 kHz), so the caller passes it; the first block's rate sets the track.
    /// `near_ms` as for [`Mp4Writer::audio`].
    pub fn adpcm(&mut self, block: &[u8], rate: u32, near_ms: i64) -> Result<(), Error> {
        if !self.with_audio || rate == 0 {
            return Ok(());
        }
        let mut pcm = AudioDecoder::new(AudioCodec::Adpcm)?.decode(block)?;
        pcm.rate = rate;
        if pcm.samples.is_empty() {
            return Ok(());
        }
        let bytes: Vec<u8> = pcm
            .samples
            .iter()
            .flat_map(|s| ((s * 32768.0).round().clamp(-32768.0, 32767.0) as i16).to_le_bytes())
            .collect();
        let frames = (pcm.samples.len() / usize::from(pcm.channels.max(1))) as i64;
        let track = AudioTrack::Pcm {
            rate: pcm.rate,
            channels: pcm.channels.max(1),
        };
        self.put_audio(track, &bytes, frames, near_ms)
    }

    /// Write one audio packet of `samples` samples (per channel) in format `track`. The
    /// first one sets the sound track up; one in another format is dropped (a track can't
    /// change codec).
    fn put_audio(
        &mut self,
        track: AudioTrack,
        payload: &[u8],
        samples: i64,
        near_ms: i64,
    ) -> Result<(), Error> {
        if self.track.is_none() {
            self.track = Some(track);
        }
        if !self.started && !self.pending.is_empty() {
            self.begin()?;
        }
        let (Some(cur), true, Some(tb)) = (self.track, self.started, self.audio_tb) else {
            // Before any video: nothing to time it against.
            return Ok(());
        };
        if !cur.same_kind(track) {
            return Ok(());
        }
        let rate = i64::from(cur.rate());
        let origin = self.origin_ms.unwrap_or(near_ms);
        // Sound from before the clip's first frame isn't in the clip.
        if near_ms < origin {
            return Ok(());
        }
        let near = (near_ms - origin) * rate / 1000;
        // Times only rise: sound runs on by its sample count, and jumps ahead only after a
        // gap. Stamped earlier than that (it arrived in a burst), it still follows on.
        let at = match self.next_sample {
            Some(n) if (near - n) * 1000 / rate <= AUDIO_SLIP_MS => n,
            _ => near,
        };
        self.next_sample = Some(at + samples);
        let mut pkt = ff::Packet::copy(payload);
        pkt.set_stream(1);
        pkt.set_pts(Some(at));
        pkt.set_dts(Some(at));
        pkt.set_duration(samples);
        pkt.rescale_ts(ff::Rational(1, rate as i32), tb);
        pkt.write_interleaved(&mut self.out)?;
        Ok(())
    }

    /// Complete the file. Errors if no video key frame was ever written.
    pub fn finish(mut self) -> Result<u64, Error> {
        if !self.started {
            self.begin()?;
        }
        if !self.started {
            return Err(Error::Ffmpeg(ff::Error::InvalidData));
        }
        self.out.write_trailer()?;
        Ok(self.frames)
    }
}

/// Copy `data` into `p`'s extradata (FFmpeg-allocated, padded).
unsafe fn set_extradata(p: *mut ffi::AVCodecParameters, data: &[u8]) {
    if data.is_empty() {
        return;
    }
    unsafe {
        let pad = ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize;
        let buf = ffi::av_mallocz(data.len() + pad) as *mut u8;
        if buf.is_null() {
            return;
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), buf, data.len());
        (*p).extradata = buf;
        (*p).extradata_size = data.len() as i32;
    }
}

/// Width and height of a key frame's picture (decoded once in software).
fn picture_size(codec: Codec, key_au: &[u8]) -> Result<(u32, u32), Error> {
    let mut d = Decoder::new(codec, HwMode::Off)?;
    let mut frames = d.decode(key_au, None)?;
    if frames.is_empty() {
        frames = d.flush()?;
    }
    frames
        .first()
        .map(|f| (f.width, f.height))
        .ok_or(Error::Ffmpeg(ff::Error::InvalidData))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aac_config_from_an_adts_header() {
        // AAC-LC, 16 kHz (index 8), mono: what the cameras send.
        let h = [0xFF, 0xF1, 0x60, 0x40, 0x10, 0x1F, 0xFC];
        let c = AacConfig::from_adts(&h).unwrap();
        assert_eq!(c.rate, 16000);
        assert_eq!(c.channels, 1);
        // object 2 (LC), index 8, 1 channel: 00010 1000 0001 000.
        assert_eq!(c.asc, [0x14, 0x08]);
        assert!(AacConfig::from_adts(&[0u8; 7]).is_none());
    }

    #[test]
    fn adts_payload_strips_the_header() {
        // 7-byte header (no CRC), total length 10.
        let f = [0xFF, 0xF1, 0x60, 0x40, 0x01, 0x5F, 0xFC, 1, 2, 3];
        assert_eq!(adts_payload(&f), Some(&[1u8, 2, 3][..]));
        // With CRC (protection_absent = 0): 9-byte header.
        let f = [0xFF, 0xF0, 0x60, 0x40, 0x01, 0x7F, 0xFC, 0, 0, 9, 8];
        assert_eq!(adts_payload(&f), Some(&[9u8, 8][..]));
        assert_eq!(adts_payload(&[1, 2, 3]), None);
    }

    #[test]
    fn finds_parameter_sets() {
        // H.264: SPS (7), PPS (8), IDR slice (5), with 4- and 3-byte start codes.
        let au = [
            0, 0, 0, 1, 0x67, 0xAA, 0, 0, 1, 0x68, 0xBB, 0, 0, 0, 1, 0x65, 0xCC,
        ];
        assert_eq!(
            parameter_sets(Codec::H264, &au),
            [0, 0, 0, 1, 0x67, 0xAA, 0, 0, 0, 1, 0x68, 0xBB]
        );
        // HEVC: VPS (32 → 0x40), SPS (33 → 0x42), PPS (34 → 0x44), IDR (19 → 0x26).
        let au = [
            0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 1, 0, 0, 1, 0x44, 1, 0, 0, 1, 0x26, 1,
        ];
        assert_eq!(parameter_sets(Codec::Hevc, &au).len(), 3 * 6);
    }
}
