//! Decode a probe recording as fast as possible and report frames in/out, errors and speed.
//!
//!     cargo run -p video --example replay -- probe-out/ch0_sub.h264 [auto|off]

use std::time::Instant;

use video::{Codec, Decoder, HwMode};

fn main() {
    let mut args = std::env::args().skip(1);
    let es = args
        .next()
        .expect("usage: replay <file.h264|.hevc> [auto|off]");
    let mode = match args.next().as_deref() {
        Some("off") => HwMode::Off,
        _ => HwMode::Auto,
    };
    let path = std::path::Path::new(&es);
    let stem = path.file_stem().unwrap().to_string_lossy();
    let index = path.with_file_name(format!("{stem}_index.jsonl"));
    let codec = if es.ends_with(".hevc") {
        Codec::Hevc
    } else {
        Codec::H264
    };
    let data = std::fs::read(&es).expect("read es");
    let mut aus = Vec::new();
    let mut off = 0usize;
    for line in std::fs::read_to_string(&index).expect("read index").lines() {
        let kind = line
            .split("\"kind\":\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .unwrap_or("");
        if kind != "I" && kind != "P" {
            continue;
        }
        let bytes: usize = line
            .split("\"bytes\":")
            .nth(1)
            .unwrap()
            .split([',', '}'])
            .next()
            .unwrap()
            .parse()
            .unwrap();
        aus.push((kind == "I", &data[off..off + bytes]));
        off += bytes;
    }

    let mut dec = Decoder::new(codec, mode).expect("decoder");
    let (mut out, mut errs, mut hw) = (0usize, 0usize, 0usize);
    let t0 = Instant::now();
    for (i, (key, au)) in aus.iter().enumerate() {
        match dec.decode(au, Some(i as i64)) {
            Ok(frames) => {
                if frames.len() != 1 {
                    println!(
                        "AU {i} ({}) → {} frames",
                        if *key { "I" } else { "P" },
                        frames.len()
                    );
                }
                out += frames.len();
                hw += frames.iter().filter(|f| f.hw).count();
            }
            Err(e) => {
                errs += 1;
                println!("AU {i} ({}) error: {e}", if *key { "I" } else { "P" });
            }
        }
    }
    let flushed = dec.flush().map(|f| f.len()).unwrap_or(0);
    let el = t0.elapsed();
    println!(
        "{mode:?} ({}): {} AUs in → {out} frames (+{flushed} at flush), {hw} hw, {errs} errors, {:.0} fps decode speed",
        dec.hw_backend().unwrap_or("software"),
        aus.len(),
        aus.len() as f64 / el.as_secs_f64()
    );
}
