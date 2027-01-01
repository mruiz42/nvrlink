//! nvrlink-probe: M0 risk spike.
//!
//! Logs in to a camera or NVR over the port-9000 protocol, reports device info and
//! capabilities, then records a few seconds of video (and audio, if present) per channel.
//! The password is prompted for (or read from NVRLINK_PASSWORD) and is never written to disk.

mod abilities;
mod clips;
mod conns;
mod discover;
mod dissect;
mod ptz;
mod replay;
mod settings;
mod shared;
mod talk;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bc::bc_protocol::{
    BcCamera, BcCameraOpt, ConnectionProtocol, Credentials, DiscoveryMethods, StreamKind,
};
use bc::bcmedia::model::{BcMedia, VideoType};
use serde_json::json;

const HELP: &str = "\
nvrlink-probe: test the port-9000 protocol against your camera/NVR

USAGE:
    nvrlink-probe --host <IP> [OPTIONS]
    nvrlink-probe connections --host <IP> [--count N]   how many sign-ins the device takes
    nvrlink-probe shared --host <IP> [--channels 0-6]   several cameras on one connection
    nvrlink-probe clips --host <IP> [--channels 0-6] [--seconds 60]
                                                        download speed, live during a
                                                        download, two previews of one channel
    nvrlink-probe ptz --host <IP> [--seconds 10]        list presets, nudge a pan/tilt camera
                                                        each way and back (tenths of a second)
    nvrlink-probe talk --host <IP> [--channels N] [--seconds 3] [--nibbles both|low|high]
                       [--via stream|buffer]            talk ability, then a tone through the
                                                        camera's speaker (one channel)
    nvrlink-probe abilities --host <IP> [--channels all|0-6]
                                                        PTZ and two-way-audio ability entries,
                                                        preset counts and talk replies per
                                                        channel (nothing moves or plays)
    nvrlink-probe settings --host <IP> [--channels all|0-6]
                                                        camera settings, private values masked
                                                        (reads only; wakes battery cameras)
    nvrlink-probe settings --host <IP> --channels N --roundtrip <GET>/<SET>:<PATH>=<VALUE>
                                                        change one setting, check it, restore
                                                        it, e.g. 208/209:LedState/lightState=open
    nvrlink-probe discover [--seconds 5] [--show-ip]    which devices answer a LAN search
                                                        (no sign-in; addresses masked)

OPTIONS:
    --host <IP>            Camera or NVR IP address (required)
    --port <PORT>          Port [default: 9000]
    --user <USER>          Username [default: admin]
    --channels <LIST>      Channels to record: e.g. 0 or 0,1,2 or all [default: 0]
    --stream <sub|main>    Stream to record [default: sub]
    --seconds <N>          Seconds to record per channel [default: 10]
    --out <DIR>            Output directory [default: ./probe-out]
    --no-snapshot          Skip the snapshot test
    --count <N>            connections: most connections to open at once [default: 32]
    --nibbles <ORDER>      talk: ADPCM nibble order to try: both, low or high [default: both]
    --via <WAY>            talk: stream (one block per message, waits for replies) or
                           buffer (four blocks per message) [default: stream]
    -h, --help             Show this help

The password is read from NVRLINK_PASSWORD if set, otherwise prompted for (not echoed).
Set RUST_LOG=debug for protocol-level logs.
";

struct Args {
    host: IpAddr,
    port: u16,
    user: String,
    channels: String,
    stream: StreamKind,
    seconds: u64,
    out: PathBuf,
    snapshot: bool,
    count: usize,
    nibbles: String,
    via: String,
    roundtrip: Option<String>,
}

fn parse_args() -> Result<Args> {
    let mut host = None;
    let mut a = Args {
        host: IpAddr::from([0, 0, 0, 0]),
        port: 9000,
        user: "admin".into(),
        channels: "0".into(),
        stream: StreamKind::Sub,
        seconds: 10,
        out: PathBuf::from("probe-out"),
        snapshot: true,
        count: 32,
        nibbles: "both".into(),
        via: "stream".into(),
        roundtrip: None,
    };
    let mut it = std::env::args().skip(1).filter(|a| {
        !matches!(
            a.as_str(),
            "replay"
                | "connections"
                | "shared"
                | "clips"
                | "ptz"
                | "talk"
                | "abilities"
                | "settings"
        )
    });
    while let Some(arg) = it.next() {
        let mut val = || it.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--host" => host = Some(val()?.parse().context("--host must be an IP address")?),
            "--port" => a.port = val()?.parse().context("--port must be a number")?,
            "--user" => a.user = val()?,
            "--channels" => a.channels = val()?,
            "--stream" => {
                a.stream = match val()?.as_str() {
                    "sub" => StreamKind::Sub,
                    "main" => StreamKind::Main,
                    other => bail!("--stream must be sub or main, got {other}"),
                }
            }
            "--seconds" => a.seconds = val()?.parse().context("--seconds must be a number")?,
            "--out" => a.out = PathBuf::from(val()?),
            "--roundtrip" => a.roundtrip = Some(val()?),
            "--no-snapshot" => a.snapshot = false,
            "--count" => a.count = val()?.parse().context("--count must be a number")?,
            "--nibbles" => {
                a.nibbles = val()?;
                if !matches!(a.nibbles.as_str(), "both" | "low" | "high") {
                    bail!("--nibbles must be both, low or high");
                }
            }
            "--via" => {
                a.via = val()?;
                if !matches!(a.via.as_str(), "stream" | "buffer") {
                    bail!("--via must be stream or buffer");
                }
            }
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            other => bail!("unknown argument {other} (see --help)"),
        }
    }
    a.host = host.context("--host is required (see --help)")?;
    Ok(a)
}

fn password() -> Result<String> {
    if let Ok(p) = std::env::var("NVRLINK_PASSWORD") {
        return Ok(p);
    }
    rpassword::prompt_password("Password: ").context("could not read password")
}

async fn connect(a: &Args, password: &str, channel: u8) -> Result<BcCamera> {
    let opts = BcCameraOpt {
        name: format!("ch{channel}"),
        channel_id: channel,
        addrs: vec![a.host],
        uid: None,
        port: Some(a.port),
        protocol: ConnectionProtocol::Tcp,
        discovery: DiscoveryMethods::None,
        max_discovery_retries: 1,
        credentials: Credentials {
            username: a.user.clone(),
            password: Some(password.to_owned()),
        },
        // NVRLINK_TRACE_XML=1 + RUST_LOG=bairelay_neolink_core=trace logs decrypted XML.
        debug: std::env::var_os("NVRLINK_TRACE_XML").is_some(),
    };
    let cam = tokio::time::timeout(Duration::from_secs(15), BcCamera::new(&opts))
        .await
        .context("timed out connecting")?
        .with_context(|| format!("could not connect to {}:{}", a.host, a.port))?;
    tokio::time::timeout(Duration::from_secs(15), cam.login())
        .await
        .context("timed out logging in")?
        .context("login failed (wrong user/password, or unsupported firmware)")?;
    Ok(cam)
}

fn write_text(dir: &Path, name: &str, text: &str) -> Result<()> {
    std::fs::write(dir.join(name), text).with_context(|| format!("writing {name}"))
}

/// Records one channel and returns its JSON summary.
async fn record(a: &Args, cam: &BcCamera, channel: u8) -> Result<serde_json::Value> {
    let stream = cam
        .start_video(a.stream, 0, false)
        .await
        .context("start_video failed")?;
    let tag = format!(
        "ch{channel}_{}",
        if a.stream == StreamKind::Main {
            "main"
        } else {
            "sub"
        }
    );
    dump(a, stream, channel, &tag, a.seconds).await
}

/// Write a BcMedia stream to `<tag>.h264|hevc`, `<tag>.aac` and `<tag>_index.jsonl`.
async fn dump(
    a: &Args,
    mut stream: bc::bc_protocol::StreamData,
    channel: u8,
    tag: &str,
    seconds: u64,
) -> Result<serde_json::Value> {
    let mut video: Option<(VideoType, std::fs::File)> = None;
    let mut aac: Option<std::fs::File> = None;
    let mut adpcm: Option<std::fs::File> = None;
    let mut index = std::io::BufWriter::new(std::fs::File::create(
        a.out.join(format!("{tag}_index.jsonl")),
    )?);
    let (mut iframes, mut pframes, mut aac_frames, mut adpcm_frames) = (0u64, 0u64, 0u64, 0u64);
    let (mut video_bytes, mut first_video, mut last_video) =
        (0u64, None::<Instant>, None::<Instant>);
    let mut info = serde_json::Value::Null;
    let mut mixed_codec = false;

    let start = Instant::now();
    let deadline = start + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        let left = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        let media = match tokio::time::timeout(left.min(Duration::from_secs(10)), stream.get_data())
            .await
        {
            Err(_) if Instant::now() >= deadline => break,
            // Downloads just stop sending when done.
            Err(_) if video_bytes > 0 => break,
            Err(_) => bail!("no media received for 10 s"),
            // Playback and downloads end by themselves.
            Ok(Err(_)) if Instant::now() > start + Duration::from_millis(500) => break,
            Ok(r) => r.context("stream ended")?.context("media parse error")?,
        };
        let wall_ms = start.elapsed().as_millis() as u64;
        match media {
            BcMedia::InfoV1(i) => {
                info = json!({"type": "InfoV1", "width": i.video_width, "height": i.video_height, "fps": i.fps});
            }
            BcMedia::InfoV2(i) => {
                info = json!({"type": "InfoV2", "width": i.video_width, "height": i.video_height, "fps": i.fps});
            }
            BcMedia::Iframe(f) => {
                if video.is_none() {
                    let ext = match f.video_type {
                        VideoType::H264 => "h264",
                        VideoType::H265 => "hevc",
                    };
                    video = Some((
                        f.video_type,
                        std::fs::File::create(a.out.join(format!("{tag}.{ext}")))?,
                    ));
                }
                let (vt, file) = video.as_mut().unwrap();
                mixed_codec |= std::mem::discriminant(vt) != std::mem::discriminant(&f.video_type);
                file.write_all(&f.data)?;
                iframes += 1;
                video_bytes += f.data.len() as u64;
                first_video.get_or_insert_with(Instant::now);
                last_video = Some(Instant::now());
                writeln!(
                    index,
                    "{}",
                    json!({"kind": "I", "us": f.microseconds, "time": f.time, "bytes": f.data.len(), "wall_ms": wall_ms})
                )?;
            }
            BcMedia::Pframe(f) => {
                // P-frames before the first I-frame can't be decoded; skip them.
                let Some((vt, file)) = video.as_mut() else {
                    continue;
                };
                mixed_codec |= std::mem::discriminant(vt) != std::mem::discriminant(&f.video_type);
                file.write_all(&f.data)?;
                pframes += 1;
                video_bytes += f.data.len() as u64;
                last_video = Some(Instant::now());
                writeln!(
                    index,
                    "{}",
                    json!({"kind": "P", "us": f.microseconds, "bytes": f.data.len(), "wall_ms": wall_ms})
                )?;
            }
            BcMedia::Aac(f) => {
                let file = match &mut aac {
                    Some(f) => f,
                    None => aac.insert(std::fs::File::create(a.out.join(format!("{tag}.aac")))?),
                };
                file.write_all(&f.data)?;
                aac_frames += 1;
                writeln!(
                    index,
                    "{}",
                    json!({"kind": "aac", "bytes": f.data.len(), "wall_ms": wall_ms})
                )?;
            }
            BcMedia::Adpcm(f) => {
                let file = match &mut adpcm {
                    Some(f) => f,
                    None => {
                        adpcm.insert(std::fs::File::create(a.out.join(format!("{tag}.adpcm")))?)
                    }
                };
                file.write_all(&f.data)?;
                adpcm_frames += 1;
                writeln!(
                    index,
                    "{}",
                    json!({"kind": "adpcm", "bytes": f.data.len(), "wall_ms": wall_ms})
                )?;
            }
        }
    }
    let _ = stream.shutdown().await;
    index.flush()?;

    let frames = iframes + pframes;
    let fps = match (first_video, last_video) {
        (Some(f), Some(l)) if frames > 1 && l > f => (frames - 1) as f64 / (l - f).as_secs_f64(),
        _ => 0.0,
    };
    let codec = video.as_ref().map(|(vt, _)| match vt {
        VideoType::H264 => "H.264",
        VideoType::H265 => "HEVC",
    });
    Ok(json!({
        "channel": channel,
        "stream": tag,
        "codec": codec,
        "mixed_codec": mixed_codec,
        "stream_info": info,
        "iframes": iframes,
        "pframes": pframes,
        "measured_fps": (fps * 10.0).round() / 10.0,
        "video_kbps": (video_bytes * 8 / 1000).checked_div(seconds).unwrap_or(0),
        "video_bytes": video_bytes,
        "elapsed_s": (start.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        "aac_frames": aac_frames,
        "adpcm_frames": adpcm_frames,
    }))
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("dissect") {
        return dissect::run(dissect::parse(std::env::args().skip(2))?);
    }
    let mode = std::env::args().nth(1);
    let replay_mode = mode.as_deref() == Some("replay");
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    if mode.as_deref() == Some("discover") {
        return discover::run(&discover::parse(std::env::args().skip(2))?);
    }
    let a = parse_args()?;
    if replay_mode {
        std::fs::create_dir_all(&a.out)?;
        return replay::run(&a, &password()?).await;
    }
    if mode.as_deref() == Some("shared") {
        return shared::run(&a, &password()?).await;
    }
    if mode.as_deref() == Some("ptz") {
        return ptz::run(&a, &password()?).await;
    }
    if mode.as_deref() == Some("abilities") {
        return abilities::run(&a, &password()?).await;
    }
    if mode.as_deref() == Some("settings") {
        return settings::run(&a, &password()?).await;
    }
    if mode.as_deref() == Some("talk") {
        return talk::run(&a, &password()?).await;
    }
    if mode.as_deref() == Some("clips") {
        std::fs::create_dir_all(&a.out)?;
        return clips::run(&a, &password()?).await;
    }
    if mode.as_deref() == Some("connections") {
        return conns::run(&a, &password()?).await;
    }
    std::fs::create_dir_all(&a.out).with_context(|| format!("creating {}", a.out.display()))?;
    let pw = password()?;
    let mut report = BTreeMap::new();

    println!("Connecting to {}:{} as {} …", a.host, a.port, a.user);
    let cam = connect(&a, &pw, 0).await?;
    println!("✔ login OK");

    match cam.version().await {
        Ok(v) => {
            println!(
                "  model: {}  firmware: {}  name: {}",
                v.model.as_deref().unwrap_or("?"),
                v.firmwareVersion,
                v.name
            );
            report.insert("version", json!({"model": v.model, "firmware": v.firmwareVersion, "hardware": v.hardwareVersion, "name": v.name}));
        }
        Err(e) => println!("  ! version query failed: {e}"),
    }
    let mut channel_num = None;
    match cam.get_support().await {
        Ok(s) => {
            channel_num = s.channel_num;
            println!(
                "  channels: {}",
                s.channel_num.map_or("?".into(), |n| n.to_string())
            );
            // What nvrlink's "no built-in AI" rule sees per channel (msg 199 `aitype`).
            for item in &s.items {
                println!(
                    "  channel {}: aitype {}  built-in AI: {}",
                    item.chn_id,
                    item.ai_type.map_or("-".into(), |t| t.to_string()),
                    match item.has_builtin_ai() {
                        Some(true) => "yes",
                        Some(false) => "no (motion only)",
                        None => "unknown",
                    }
                );
            }
            write_text(&a.out, "support.txt", &format!("{s:#?}"))?;
            report.insert("channel_num", json!(s.channel_num));
        }
        Err(e) => println!("  ! support query failed: {e}"),
    }
    match cam.get_abilityinfo().await {
        Ok(ab) => write_text(&a.out, "abilities.txt", &format!("{ab:#?}"))?,
        Err(e) => println!("  ! ability query failed: {e}"),
    }
    match cam.get_stream_info().await {
        Ok(si) => write_text(&a.out, "stream_info.txt", &format!("{si:#?}"))?,
        Err(e) => println!("  ! stream info query failed: {e}"),
    }

    let channels: Vec<u8> = if a.channels == "all" {
        (0..channel_num.unwrap_or(1).min(64) as u8).collect()
    } else {
        a.channels
            .split(',')
            .map(|c| c.trim().parse().context("bad --channels value"))
            .collect::<Result<_>>()?
    };

    let mut results = Vec::new();
    for ch in channels {
        println!("Channel {ch}: recording {} s …", a.seconds);
        let ch_cam;
        let cam_ref = if ch == 0 {
            &cam
        } else {
            match connect(&a, &pw, ch).await {
                Ok(c) => {
                    ch_cam = c;
                    &ch_cam
                }
                Err(e) => {
                    println!("  ✘ {e:#}");
                    results.push(json!({"channel": ch, "error": format!("{e:#}")}));
                    continue;
                }
            }
        };
        if a.snapshot {
            match tokio::time::timeout(Duration::from_secs(15), cam_ref.get_snapshot()).await {
                Ok(Ok(jpg)) => {
                    std::fs::write(a.out.join(format!("ch{ch}_snapshot.jpg")), &jpg)?;
                    println!("  ✔ snapshot {} KB", jpg.len() / 1024);
                }
                Ok(Err(e)) => println!("  ! snapshot failed: {e}"),
                Err(_) => println!("  ! snapshot timed out"),
            }
        }
        match record(&a, cam_ref, ch).await {
            Ok(r) => {
                println!(
                    "  ✔ {} {}  {} I / {} P frames  {:.1} fps  {} kbps  audio: {}",
                    r["codec"].as_str().unwrap_or("no video"),
                    r["stream_info"]["width"]
                        .as_u64()
                        .map_or(String::new(), |w| format!(
                            "{w}x{}",
                            r["stream_info"]["height"]
                        )),
                    r["iframes"],
                    r["pframes"],
                    r["measured_fps"].as_f64().unwrap_or(0.0),
                    r["video_kbps"],
                    if r["aac_frames"].as_u64() > Some(0) {
                        "AAC"
                    } else if r["adpcm_frames"].as_u64() > Some(0) {
                        "ADPCM"
                    } else {
                        "none"
                    },
                );
                results.push(r);
            }
            Err(e) => {
                println!("  ✘ {e:#}");
                results.push(json!({"channel": ch, "error": format!("{e:#}")}));
            }
        }
    }
    report.insert("channels", json!(results));
    let summary = serde_json::to_string_pretty(&report)?;
    write_text(&a.out, "summary.json", &summary)?;
    println!(
        "\nWrote {} (summary.json, recordings, capability dumps).",
        a.out.display()
    );
    println!(
        "Play a recording with e.g.: ffplay {}/ch0_sub.<h264|hevc>",
        a.out.display()
    );
    Ok(())
}
