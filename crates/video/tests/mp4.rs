//! Writes synthetic camera-like clips (Annex-B video plus AAC ADTS audio) to MP4 and
//! reads them back. Skipped if the `ffmpeg` CLI or this FFmpeg build's mp4 support is
//! missing.

use std::path::{Path, PathBuf};
use std::process::Command;

use video::{Codec, Mp4Writer, ff};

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

fn write(codec: Codec, audio: bool) {
    // Tests run at the same time: each makes its own clip.
    let Some(clip) = make_clip(codec, &format!("{codec:?}-{audio}")) else {
        eprintln!("skipping: ffmpeg/{codec:?} encoder not available");
        return;
    };
    let aus = access_units(&clip);
    let _ = std::fs::remove_file(&clip);
    let out = std::env::temp_dir().join(format!(
        "nvrlink-mp4-{}-{codec:?}-{audio}.mp4",
        std::process::id()
    ));
    let mut w = match Mp4Writer::create(&out, codec, audio) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("skipping: no mp4 muxer ({e})");
            return;
        }
    };
    // Camera time: 100 ms apart, starting at an arbitrary device-local ms. A leading
    // P-frame (before any key frame) must be dropped.
    let t0 = 1_764_000_000_000i64;
    w.video(&aus[1].0, false, t0 - 100).unwrap();
    for (i, (au, key)) in aus.iter().enumerate() {
        let ms = t0 + i as i64 * 100;
        w.video(au, *key, ms).unwrap();
        if audio {
            // 16 kHz: 1024 samples = 64 ms, so a frame and a half per video frame.
            let n = if i % 2 == 0 { 2 } else { 1 };
            w.audio(&SILENT_FRAME.repeat(n), ms).unwrap();
        }
    }
    assert_eq!(w.finish().unwrap(), FRAMES as u64);

    let input = match ff::format::input(&out) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("skipping read-back: no mov demuxer ({e})");
            let _ = std::fs::remove_file(&out);
            return;
        }
    };
    let streams: Vec<_> = input.streams().collect();
    assert_eq!(streams.len(), if audio { 2 } else { 1 });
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
    if audio {
        let a = &streams[1];
        assert_eq!(a.parameters().id(), ff::codec::Id::AAC);
        let asecs = a.duration() as f64 * f64::from(a.time_base());
        assert!((2.5..=3.5).contains(&asecs), "audio lasts {asecs} s");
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

#[test]
fn h264_with_audio() {
    write(Codec::H264, true);
}

#[test]
fn h264_without_audio() {
    write(Codec::H264, false);
}

#[test]
fn hevc_with_audio() {
    write(Codec::Hevc, true);
}
