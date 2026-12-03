//! Writes synthetic camera-like clips (Annex-B video plus AAC ADTS or ADPCM audio) to MP4
//! and reads them back. Skipped, loudly, if the `ffmpeg` CLI or this FFmpeg build's mp4
//! support is missing (see `common::skip`).

use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

use video::{AudioCodec, AudioDecoder, Codec, Mp4Writer, ff};

const FRAMES: usize = 30;

fn make_clip(codec: Codec, tag: &str) -> Option<PathBuf> {
    let (enc, fmt) = match codec {
        Codec::H264 => ("libx264", "h264"),
        Codec::Hevc => ("libx265", "hevc"),
    };
    let path = std::env::temp_dir().join(format!("nvrlink-mp4-{}-{tag}.{fmt}", std::process::id()));
    let ok = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=10",
        ])
        .args([
            "-frames:v",
            &FRAMES.to_string(),
            "-c:v",
            enc,
            "-pix_fmt",
            "yuv420p",
        ])
        .args(["-bf", "0", "-g", "10", "-f", fmt])
        .arg(&path)
        .status()
        .ok()?
        .success();
    ok.then_some(path)
}

fn access_units(path: &Path) -> Vec<(Vec<u8>, bool)> {
    let mut input = ff::format::input(path).expect("open clip");
    input
        .packets()
        .map(|(_, p)| (p.data().unwrap().to_vec(), p.is_key()))
        .collect()
}

/// One AAC-LC 16 kHz mono ADTS frame of silence (as the cameras send).
const SILENT_FRAME: [u8; 13] = [
    0xff, 0xf1, 0x60, 0x40, 0x01, 0xbf, 0xfc, 0x01, 0x18, 0x20, 0x07, 0x00, 0x00,
];

/// One generated DVI-4 / IMA ADPCM block as a camera sends it: predictor 0 and step index
/// 0, then 64 ms of samples at `rate` (256 bytes, 512 samples at 8 kHz) of steps up,
/// then down.
fn adpcm_block(rate: u32) -> Vec<u8> {
    let mut b = vec![0, 0, 0, 0];
    let bytes = rate as usize * 64 / 1000 / 2;
    b.extend((0..bytes).map(|i| if i / 32 % 2 == 0 { 0x33 } else { 0xBB }));
    b
}

/// `adpcm_rate` is the camera's ADPCM rate (unused for the other audio).
fn write(codec: Codec, audio: Option<AudioCodec>, adpcm_rate: u32) {
    // Tests run at the same time: each makes its own clip.
    let Some(clip) = make_clip(codec, &format!("{codec:?}-{audio:?}-{adpcm_rate}")) else {
        common::skip(&format!("no ffmpeg CLI with the {codec:?} encoder"));
        return;
    };
    let aus = access_units(&clip);
    let _ = std::fs::remove_file(&clip);
    let out = std::env::temp_dir().join(format!(
        "nvrlink-mp4-{}-{codec:?}-{audio:?}-{adpcm_rate}.mp4",
        std::process::id()
    ));
    let mut w = match Mp4Writer::create(&out, codec, audio.is_some()) {
        Ok(w) => w,
        Err(e) => {
            common::skip(&format!("no mp4 muxer ({e})"));
            return;
        }
    };
    let mut sent_pcm = Vec::new();
    // Camera time: 100 ms apart, starting at an arbitrary device-local ms. A leading
    // P-frame (before any key frame) must be dropped.
    let t0 = 1_764_000_000_000i64;
    w.video(&aus[1].0, false, t0 - 100).unwrap();
    for (i, (au, key)) in aus.iter().enumerate() {
        let ms = t0 + i as i64 * 100;
        w.video(au, *key, ms).unwrap();
        // 1024 samples at 16 kHz and 512 at 8 kHz are both 64 ms: one and a half
        // packets per video frame.
        let n = if i % 2 == 0 { 2 } else { 1 };
        match audio {
            Some(AudioCodec::Aac) => w.audio(&SILENT_FRAME.repeat(n), ms).unwrap(),
            Some(AudioCodec::Adpcm) => {
                for _ in 0..n {
                    let block = adpcm_block(adpcm_rate);
                    w.adpcm(&block, adpcm_rate, ms).unwrap();
                    let pcm = AudioDecoder::new(AudioCodec::Adpcm)
                        .unwrap()
                        .decode(&block)
                        .unwrap();
                    sent_pcm.extend(pcm.samples.iter().map(|s| (s * 32768.0) as i16));
                }
            }
            None => {}
        }
    }
    assert_eq!(w.finish().unwrap(), FRAMES as u64);

    let mut input = match ff::format::input(&out) {
        Ok(i) => i,
        Err(e) => {
            common::skip(&format!("no mov demuxer to read the clip back ({e})"));
            let _ = std::fs::remove_file(&out);
            return;
        }
    };
    let streams: Vec<_> = input.streams().collect();
    assert_eq!(streams.len(), if audio.is_some() { 2 } else { 1 });
    let v = &streams[0];
    let par = v.parameters();
    let want = match codec {
        Codec::H264 => ff::codec::Id::H264,
        Codec::Hevc => ff::codec::Id::HEVC,
    };
    assert_eq!(par.id(), want);
    let (w_px, h_px) = unsafe { ((*par.as_ptr()).width, (*par.as_ptr()).height) };
    assert_eq!((w_px, h_px), (320, 240));
    if codec == Codec::Hevc {
        let tag = unsafe { (*par.as_ptr()).codec_tag };
        assert_eq!(tag.to_le_bytes(), *b"hvc1");
    }
    // 30 frames, 100 ms apart: about 3 s.
    let secs = v.duration() as f64 * f64::from(v.time_base());
    assert!((2.8..=3.2).contains(&secs), "video lasts {secs} s");
    if let Some(codec) = audio {
        let a = &streams[1];
        let want = match codec {
            AudioCodec::Aac => ff::codec::Id::AAC,
            AudioCodec::Adpcm => ff::codec::Id::PCM_S16LE,
        };
        assert_eq!(a.parameters().id(), want);
        if codec == AudioCodec::Adpcm {
            let rate = unsafe { (*a.parameters().as_ptr()).sample_rate };
            assert_eq!(rate as u32, adpcm_rate, "the track keeps the camera's rate");
        }
        let asecs = a.duration() as f64 * f64::from(a.time_base());
        assert!((2.5..=3.5).contains(&asecs), "audio lasts {asecs} s");
    }
    drop(streams);
    if audio == Some(AudioCodec::Adpcm) {
        // The track holds exactly the decoded camera samples, in order.
        let mut got = Vec::new();
        for (st, p) in input.packets() {
            if st.index() == 1 {
                let bytes = p.data().unwrap_or_default();
                got.extend(
                    bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|b| i16::from_le_bytes(*b)),
                );
            }
        }
        assert_eq!(got.len(), sent_pcm.len());
        assert!(
            got == sent_pcm,
            "the PCM read back differs from what was sent"
        );
        // The `ffmpeg` CLI on CI (Ubuntu 22.04's 4.4) predates `ipcm` support, so the
        // decode check below is for the video and AAC clips only.
        let _ = std::fs::remove_file(&out);
        return;
    }
    // Every packet decodes cleanly with FFmpeg itself (the CLI made the clip, so it's here).
    let check = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&out)
        .args(["-f", "null", "-"])
        .output()
        .expect("run ffmpeg");
    let errors = String::from_utf8_lossy(&check.stderr);
    assert!(
        check.status.success() && errors.trim().is_empty(),
        "{errors}"
    );
    let _ = std::fs::remove_file(&out);
}

/// Sound stamped before the first key frame, then a burst of blocks that all carry the
/// same video time (as a download delivers them): the early ones are dropped, the burst
/// runs on by its sample count, and the clip is written (audio times never go back).
#[test]
fn adpcm_before_the_first_frame_and_in_bursts_keeps_times_rising() {
    let Some(clip) = make_clip(Codec::H264, "burst") else {
        common::skip("no ffmpeg CLI with the H264 encoder");
        return;
    };
    let aus = access_units(&clip);
    let _ = std::fs::remove_file(&clip);
    let out = std::env::temp_dir().join(format!("nvrlink-mp4-{}-burst.mp4", std::process::id()));
    let mut w = match Mp4Writer::create(&out, Codec::H264, true) {
        Ok(w) => w,
        Err(e) => {
            common::skip(&format!("no mp4 muxer ({e})"));
            return;
        }
    };
    let t0 = 1_764_000_000_000i64;
    let block = adpcm_block(8_000);
    for (i, (au, key)) in aus.iter().enumerate() {
        let ms = t0 + i as i64 * 100;
        w.video(au, *key, ms).unwrap();
        if i == 0 {
            // Starts the clip at t0; then 11 blocks from before it (dropped).
            w.adpcm(&block, 8_000, ms).unwrap();
            for _ in 0..11 {
                w.adpcm(&block, 8_000, t0 - 700).unwrap();
            }
        }
        if i == 5 {
            // A burst: 20 blocks (1.28 s) all stamped at this frame.
            for _ in 0..20 {
                w.adpcm(&block, 8_000, ms).unwrap();
            }
        }
    }
    assert_eq!(w.finish().unwrap(), FRAMES as u64);
    let _ = std::fs::remove_file(&out);
}

#[test]
fn h264_with_audio() {
    write(Codec::H264, Some(AudioCodec::Aac), 0);
}

#[test]
fn h264_without_audio() {
    write(Codec::H264, None, 0);
}

#[test]
fn hevc_with_audio() {
    write(Codec::Hevc, Some(AudioCodec::Aac), 0);
}

#[test]
fn h264_with_adpcm_audio_as_pcm() {
    write(Codec::H264, Some(AudioCodec::Adpcm), 8_000);
}

#[test]
fn h264_with_16khz_adpcm_audio_lasts_as_long_as_the_video() {
    // Twice the samples per block at 16 kHz: written as 8 kHz it would last twice as long.
    write(Codec::H264, Some(AudioCodec::Adpcm), 16_000);
}
