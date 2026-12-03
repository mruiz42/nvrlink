//! Decodes synthetic H.264 / HEVC clips produced by the `ffmpeg` CLI, in software and in
//! hardware (when a hardware decoder is available). Skipped, loudly, if `ffmpeg`
//! is not installed (see `common::skip`).

use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

use video::{Codec, Decoder, HwMode, ff, sniff_codec};

const W: u32 = 320;
const H: u32 = 240;
const FRAMES: usize = 30;

fn make_clip(codec: Codec, tag: &str) -> Option<PathBuf> {
    let (enc, fmt, ext) = match codec {
        Codec::H264 => ("libx264", "h264", "h264"),
        Codec::Hevc => ("libx265", "hevc", "hevc"),
    };
    let path =
        std::env::temp_dir().join(format!("nvrlink-test-{}-{tag}.{ext}", std::process::id()));
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!("testsrc=size={W}x{H}:rate=10"))
        .args([
            "-frames:v",
            &FRAMES.to_string(),
            "-c:v",
            enc,
            "-pix_fmt",
            "yuv420p",
            "-bf",
            "0",
        ])
        .args(["-f", fmt])
        .arg(&path)
        .status()
        .ok()?;
    status.success().then_some(path)
}

/// Split a raw elementary stream into access units with FFmpeg's demuxer + parser.
fn access_units(path: &Path) -> Vec<Vec<u8>> {
    let mut input = ff::format::input(path).expect("open clip");
    input
        .packets()
        .map(|(_, p)| p.data().unwrap().to_vec())
        .collect()
}

fn run(codec: Codec, mode: HwMode) {
    let Some(path) = make_clip(codec, &format!("{mode:?}")) else {
        common::skip(&format!("no ffmpeg CLI with the {codec:?} encoder"));
        return;
    };
    let aus = access_units(&path);
    let _ = std::fs::remove_file(&path);
    assert_eq!(
        sniff_codec(&aus[0]),
        Some(codec),
        "first AU should carry parameter sets"
    );

    let mut dec = Decoder::new(codec, mode).expect("decoder");
    let mut frames = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        frames.extend(dec.decode(au, Some(i as i64 * 100_000)).expect("decode"));
    }
    frames.extend(dec.flush().expect("flush"));

    assert_eq!(frames.len(), FRAMES, "{codec:?}/{mode:?}: frame count");
    let hw_frames = frames.iter().filter(|f| f.hw).count();
    eprintln!(
        "{codec:?}/{mode:?}: backend={:?}, {hw_frames}/{} frames from hardware",
        dec.hw_backend(),
        frames.len()
    );
    if mode == HwMode::Off {
        assert_eq!(hw_frames, 0);
    }
    for f in &frames {
        assert_eq!((f.width, f.height), (W, H));
        assert_eq!(f.y.len(), (W * H) as usize);
        assert_eq!(
            f.uv.len(),
            (f.chroma_width() * f.chroma_height() * 2) as usize
        );
    }
    // testsrc has bright colour bars: the luma plane must not be flat.
    let first = &frames[0];
    let (min, max) = first
        .y
        .iter()
        .fold((255u8, 0u8), |(a, b), &v| (a.min(v), b.max(v)));
    assert!(max - min > 100, "luma looks flat ({min}..{max})");
}

#[test]
fn h264_software() {
    run(Codec::H264, HwMode::Off);
}
#[test]
fn h264_auto() {
    run(Codec::H264, HwMode::Auto);
}
#[test]
fn hevc_software() {
    run(Codec::Hevc, HwMode::Off);
}
#[test]
fn hevc_auto() {
    run(Codec::Hevc, HwMode::Auto);
}
