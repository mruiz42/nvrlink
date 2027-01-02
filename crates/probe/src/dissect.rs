//! `nvrlink-probe dissect`: decode a packet capture of port-9000 traffic between a
//! Reolink client and your own device, so new protocol messages (playback, search…) can be
//! studied.
//!
//! TCP streams are reassembled by `tshark` (Wireshark's command-line tool). Each connection
//! gets its own decoder; once the device's login reply arrives, the AES key is derived from
//! the password (asked for at the prompt, never stored) and the following messages decrypt.
//! Control messages are printed with their decrypted XML; bulk binary data (video) is
//! summarised. Credentials, nonces and device identifiers are redacted from the output.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::net::IpAddr;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use bc::bc::model::BcBody;
use bc::bc::xml::BcPayloads;
use bc::pcap_decode_api::{Credentials, DecodedMessage, Direction, Session};

/// Decrypted XML text, captured from the protocol crate's trace log between messages.
static TRACE: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;
impl log::Log for Capture {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Trace
    }
    fn log(&self, r: &log::Record) {
        let msg = r.args().to_string();
        if r.level() == log::Level::Trace {
            if let Some(rest) = msg
                .strip_prefix("Extension Txt: ")
                .or_else(|| msg.strip_prefix("Payload Txt: "))
            {
                TRACE.lock().unwrap().push(rest.to_owned());
            }
        } else if r.level() <= log::Level::Warn {
            eprintln!("[{}] {msg}", r.level());
        }
    }
    fn flush(&self) {}
}

pub struct Args {
    pub pcap: PathBuf,
    pub device: IpAddr,
    pub port: u16,
    pub user: String,
    pub out: PathBuf,
    /// Only decode this client's connections.
    pub client: Option<IpAddr>,
    /// Extract playback/download media (msgs 5 and 143) into this directory.
    pub media_out: Option<PathBuf>,
    /// Session keys file: read it instead of asking for the password if it exists,
    /// otherwise write the derived keys to it.
    pub keys: PathBuf,
}

pub fn parse(mut it: impl Iterator<Item = String>) -> Result<Args> {
    let mut pcap = None;
    let mut a = Args {
        pcap: PathBuf::new(),
        device: IpAddr::from([0, 0, 0, 0]),
        port: 9000,
        user: "admin".into(),
        out: PathBuf::from("probe-out/dissect.txt"),
        client: None,
        media_out: None,
        keys: PathBuf::from("probe-out/dissect-keys.txt"),
    };
    let mut device = None;
    while let Some(arg) = it.next() {
        let mut val = || it.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--device" => device = Some(val()?.parse().context("--device must be an IP")?),
            "--port" => a.port = val()?.parse()?,
            "--user" => a.user = val()?,
            "--out" => a.out = PathBuf::from(val()?),
            "--keys" => a.keys = PathBuf::from(val()?),
            "--media-out" => a.media_out = Some(PathBuf::from(val()?)),
            "--client" => a.client = Some(val()?.parse().context("--client must be an IP")?),
            "-h" | "--help" => {
                println!(
                    "nvrlink-probe dissect <capture.pcap> --device <NVR IP> --user <USER> \
                     [--client <app IP>] [--port 9000] [--out probe-out/dissect.txt]"
                );
                std::process::exit(0);
            }
            s if !s.starts_with('-') && pcap.is_none() => pcap = Some(PathBuf::from(s)),
            s => bail!("unknown argument {s}"),
        }
    }
    a.pcap = pcap.context("give the capture file")?;
    a.device = device.context("give --device <NVR IP>")?;
    Ok(a)
}

fn msg_name(id: u32) -> &'static str {
    match id {
        1 => "LOGIN",
        2 => "LOGOUT",
        3 => "VIDEO",
        4 => "VIDEO_STOP",
        10 => "TALKABILITY",
        18 => "PTZ_CONTROL",
        31 => "MOTION_REQUEST",
        33 => "MOTION",
        58 => "ABILITY_SUPPORT",
        78 => "?VIDEO_INPUT",
        80 => "VERSION",
        93 => "PING",
        104 => "GET_GENERAL",
        109 => "SNAP",
        114 => "UID",
        143 => "?REPLAY_CUT_DOWNLOAD",
        146 => "STREAM_INFO_LIST",
        151 => "ABILITY_INFO",
        199 => "GET_SUPPORT",
        _ => "",
    }
}

/// Remove secrets and identifiers from decrypted XML.
fn redact(xml: &str) -> String {
    let mut out = xml.to_owned();
    for tag in [
        "userName",
        "password",
        "nonce",
        "token",
        "uid",
        "UID",
        "serialNumber",
        "serial",
        "mac",
        "macAddr",
        "p2pId",
        "wifiPwd",
        "key",
    ] {
        let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
        let mut from = 0;
        while let Some(s) = out[from..].find(&open) {
            let s = from + s + open.len();
            let Some(e) = out[s..].find(&close) else {
                break;
            };
            out.replace_range(s..s + e, "…");
            from = s + "…".len();
        }
    }
    out
}

fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let s = xml.find(&open)? + open.len();
    let e = xml[s..].find(&close)?;
    Some(&xml[s..s + e])
}

/// The modern login hash: hex MD5 of `value + nonce`, upper case, first 31 characters.
fn login_hash(value: &str, nonce: &str) -> String {
    let mut h = format!("{:X}", md5::compute(format!("{value}{nonce}")));
    h.truncate(31);
    h
}

fn hex(b: &[u8], n: usize) -> String {
    b.iter()
        .take(n)
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Default)]
struct BinStats {
    first_t: f64,
    last_t: f64,
    chunks: u64,
    bytes: u64,
}

pub fn run(a: Args) -> Result<()> {
    log::set_logger(&Capture).ok();
    log::set_max_level(log::LevelFilter::Trace);

    // Session keys saved by an earlier run on the same capture: "<tcp stream> <hex key>".
    let pcap_tag = format!(
        "# {}",
        a.pcap.file_name().unwrap_or_default().to_string_lossy()
    );
    let saved_keys: BTreeMap<u32, [u8; 16]> = std::fs::read_to_string(&a.keys)
        .ok()
        .filter(|t| t.lines().next() == Some(pcap_tag.as_str()))
        .map(|t| {
            t.lines()
                .filter_map(|l| {
                    let (s, k) = l.split_once(' ')?;
                    let k = k.trim().as_bytes();
                    Some((s.parse().ok()?, k.get(..16)?.try_into().ok()?))
                })
                .collect()
        })
        .unwrap_or_default();
    let password = if saved_keys.is_empty() {
        match std::env::var("NVRLINK_PASSWORD") {
            Ok(p) => p,
            Err(_) => rpassword::prompt_password(format!("Password for {}: ", a.user))?,
        }
    } else {
        println!("using saved session keys from {}", a.keys.display());
        String::new()
    };
    let mut derived_keys: BTreeMap<u32, String> = BTreeMap::new();

    let mut filter = format!(
        "tcp.port=={} && tcp.len>0 && !tcp.analysis.retransmission && !tcp.analysis.out_of_order",
        a.port
    );
    if let Some(c) = a.client {
        filter.push_str(&format!(" && ip.addr=={c}"));
    }
    let out = Command::new("tshark")
        .arg("-r")
        .arg(&a.pcap)
        .args(["-o", "tcp.desegment_tcp_streams:FALSE"])
        .args(["-Y", &filter])
        .args(["-T", "fields", "-E", "separator=\t"])
        .args([
            "-e",
            "frame.time_relative",
            "-e",
            "tcp.stream",
            "-e",
            "ip.src",
        ])
        .args(["-e", "tcp.payload"])
        .output()
        .context("running tshark (install Wireshark's command-line tools)")?;
    if !out.status.success() {
        bail!("tshark failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let text = String::from_utf8(out.stdout)?;

    let mut sessions: BTreeMap<u32, Session> = BTreeMap::new();
    // Messages that made no sense, per connection: they are stepped over, up to a point.
    let mut broken: BTreeMap<u32, u32> = BTreeMap::new();
    const MAX_BROKEN: u32 = 20;
    let mut bins: BTreeMap<(u32, &'static str, u32, u16), BinStats> = BTreeMap::new();
    let mut report = String::new();
    let mut n_msgs = 0u64;
    let mut nonces: BTreeMap<u32, String> = BTreeMap::new();
    let mut media: BTreeMap<(u32, u32), MediaOut> = BTreeMap::new();
    let device = a.device.to_string();

    for line in text.lines() {
        let mut f = line.split('\t');
        let (Some(t), Some(stream), Some(src), Some(payload)) =
            (f.next(), f.next(), f.next(), f.next())
        else {
            continue;
        };
        let t: f64 = t.parse().unwrap_or(0.0);
        let stream: u32 = stream.parse().unwrap_or(0);
        if broken.get(&stream).is_some_and(|n| *n >= MAX_BROKEN) {
            continue;
        }
        let bytes: Vec<u8> = (0..payload.len() / 2)
            .filter_map(|i| u8::from_str_radix(&payload[2 * i..2 * i + 2], 16).ok())
            .collect();
        let dir = if src == device {
            Direction::CameraToClient
        } else {
            Direction::ClientToCamera
        };
        let session = sessions
            .entry(stream)
            .or_insert_with(|| match saved_keys.get(&stream) {
                Some(k) => Session::with_aes_key(*k),
                None => Session::new(Credentials {
                    username: a.user.clone(),
                    password: Some(password.clone()),
                }),
            });
        TRACE.lock().unwrap().clear();
        let mut msgs: Vec<(DecodedMessage, Vec<String>)> = Vec::new();
        let res = session.feed_tcp(dir, &bytes, |m| {
            let traces = std::mem::take(&mut *TRACE.lock().unwrap());
            msgs.push((m, traces));
        });
        for (m, traces) in msgs {
            n_msgs += 1;
            let meta = &m.bc.meta;
            let arrow = match m.direction {
                Direction::ClientToCamera => "app → nvr",
                Direction::CameraToClient => "nvr → app",
            };
            // Bulk binary (video/download data): summarise per stream + msg.
            let binary = match &m.bc.body {
                BcBody::ModernMsg(mm) => match &mm.payload {
                    Some(BcPayloads::Binary(b)) => Some(b.clone()),
                    _ => None,
                },
                _ => None,
            };
            let mut traces = traces;
            // FullAes control messages arrive as "binary" whose decrypted form is XML.
            if let Some(d) = &m.manually_decrypted_binary
                && d.starts_with(b"<?xml")
            {
                traces.push(format!("{:?}", String::from_utf8_lossy(d)));
            }
            if let (Some(dir), Some(b), Direction::CameraToClient) =
                (&a.media_out, &binary, m.direction)
                && matches!(meta.msg_id, 5 | 143)
            {
                media
                    .entry((stream, meta.msg_id))
                    .or_insert_with(|| MediaOut::new(dir, stream, meta.msg_id))
                    .feed(b)?;
            }
            let has_xml = traces.iter().any(|t| t.contains('<'));
            if let Some(b) = &binary
                && !has_xml
            {
                let key = (stream, arrow, meta.msg_id, meta.msg_num);
                let st = bins.entry(key).or_default();
                if st.chunks == 0 {
                    st.first_t = t;
                    let _ = writeln!(
                        report,
                        "[{t:9.3}] tcp{stream} {arrow} msg {} {} num={} ch={} code={} \
                         BINARY START {} bytes: {}",
                        meta.msg_id,
                        msg_name(meta.msg_id),
                        meta.msg_num,
                        meta.channel_id,
                        meta.response_code,
                        b.len(),
                        hex(b, 48)
                    );
                    if let Some(d) = &m.manually_decrypted_binary {
                        let _ = writeln!(report, "            (decrypted view: {})", hex(d, 48));
                    }
                }
                st.chunks += 1;
                st.bytes += b.len() as u64;
                st.last_t = t;
                continue;
            }
            let _ = writeln!(
                report,
                "[{t:9.3}] tcp{stream} {arrow} msg {} {} num={} ch={} code={} class={:#06x}",
                meta.msg_id,
                msg_name(meta.msg_id),
                meta.msg_num,
                meta.channel_id,
                meta.response_code,
                meta.class
            );
            // Check the typed credentials against the app's login hashes.
            for tr in &traces {
                let raw = tr.replace("\\n", "\n");
                if let Some(n) = tag(&raw, "nonce") {
                    nonces.insert(stream, n.to_owned());
                    if !password.is_empty() {
                        // Same derivation as the protocol crate: hex MD5 of "nonce-password".
                        let k = format!("{:X}", md5::compute(format!("{n}-{password}")));
                        derived_keys.insert(stream, k[..16].to_owned());
                    }
                }
                if let (Some(u), Some(p), Some(n), false) = (
                    tag(&raw, "userName"),
                    tag(&raw, "password"),
                    nonces.get(&stream),
                    password.is_empty(),
                ) {
                    let user_ok = login_hash(&a.user, n) == u.trim_end_matches('\0');
                    let pass_ok = login_hash(&password, n) == p.trim_end_matches('\0');
                    let _ = writeln!(
                        report,
                        "            CHECK: user '{}' matches the app's login: {}; password matches: {}",
                        a.user,
                        if user_ok { "yes" } else { "NO" },
                        if pass_ok { "yes" } else { "NO" }
                    );
                }
            }
            for tr in traces {
                // The trace is a Debug-quoted string; unescape the common sequences.
                let s = tr
                    .trim_matches('"')
                    .replace("\\n", "\n")
                    .replace("\\t", "  ")
                    .replace("\\\"", "\"");
                if s == "Not Text" {
                    continue;
                }
                for l in redact(&s).lines().filter(|l| !l.trim().is_empty()) {
                    let _ = writeln!(report, "            {l}");
                }
            }
            if let (Some(b), Some(d)) = (&binary, &m.manually_decrypted_binary)
                && has_xml
                && !d.starts_with(b"<?xml")
            {
                let _ = writeln!(
                    report,
                    "            binary {} bytes: {} | decrypted: {}",
                    b.len(),
                    hex(b, 32),
                    hex(d, 32)
                );
            }
        }
        if let Err(e) = res {
            let es = e.to_string();
            let short: String = es.chars().take(300).collect();
            let n = broken.entry(stream).or_default();
            *n += 1;
            let what = if *n < MAX_BROKEN {
                "skipping the message"
            } else {
                "skipping rest"
            };
            let _ = writeln!(
                report,
                "[{t:9.3}] tcp{stream} DECODE ERROR, {what}: {short}…"
            );
            for tr in std::mem::take(&mut *TRACE.lock().unwrap()) {
                let s = tr
                    .trim_matches('"')
                    .replace("\\n", "\n")
                    .replace("\\\"", "\"");
                for l in redact(&s).lines().filter(|l| !l.trim().is_empty()) {
                    let _ = writeln!(report, "            (failed msg) {l}");
                }
            }
        }
    }

    for (k, mo) in &media {
        println!(
            "media tcp{} msg {}: {} video frames, {} audio frames, {} parse errors → {}",
            k.0,
            k.1,
            mo.video,
            mo.audio,
            mo.errors,
            mo.base.display()
        );
    }
    let _ = writeln!(report, "\n== binary transfers");
    for ((stream, arrow, id, num), st) in &bins {
        let secs = (st.last_t - st.first_t).max(0.001);
        let _ = writeln!(
            report,
            "tcp{stream} {arrow} msg {id} {} num={num}: {} chunks, {} bytes over {:.1} s \
             ({:.0} kB/s), t={:.1}..{:.1}",
            msg_name(*id),
            st.chunks,
            st.bytes,
            secs,
            st.bytes as f64 / secs / 1000.0,
            st.first_t,
            st.last_t
        );
    }
    if let Some(dir) = a.out.parent() {
        std::fs::create_dir_all(dir).ok();
    }
    std::fs::write(&a.out, &report)?;
    if !derived_keys.is_empty() {
        let mut k = pcap_tag.clone();
        for (s, key) in &derived_keys {
            let _ = write!(k, "\n{s} {key}");
        }
        std::fs::write(&a.keys, k + "\n")?;
        println!(
            "session keys for this capture saved to {}",
            a.keys.display()
        );
    }
    println!(
        "decoded {n_msgs} messages from {} connections → {}",
        sessions.len(),
        a.out.display()
    );
    if !broken.is_empty() {
        println!(
            "{} connection(s) hit a decode error (see the report)",
            broken.len()
        );
    }
    Ok(())
}

/// Writes BcMedia from playback/download messages as `<base>.h264|hevc` + `_index.jsonl`
/// (the format `nvrlink --file` replays).
struct MediaOut {
    base: PathBuf,
    buf: bytes::BytesMut,
    es: Option<std::fs::File>,
    index: std::fs::File,
    video: u64,
    audio: u64,
    errors: u64,
}

impl MediaOut {
    fn new(dir: &std::path::Path, stream: u32, msg_id: u32) -> Self {
        std::fs::create_dir_all(dir).ok();
        let base = dir.join(format!("tcp{stream}_msg{msg_id}"));
        let index = std::fs::File::create(base.with_file_name(format!(
            "{}_index.jsonl",
            base.file_name().unwrap().to_string_lossy()
        )))
        .expect("create index");
        Self {
            base,
            buf: bytes::BytesMut::new(),
            es: None,
            index,
            video: 0,
            audio: 0,
            errors: 0,
        }
    }

    fn feed(&mut self, data: &[u8]) -> Result<()> {
        use bc::bcmedia::model::{BcMedia, VideoType};
        use std::io::Write as _;
        if std::env::var_os("NVRLINK_DISSECT_RAW").is_some() {
            let mut raw = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.base.with_extension("raw"))?;
            raw.write_all(&(data.len() as u32).to_le_bytes())?;
            raw.write_all(data)?;
        }
        self.buf.extend_from_slice(data);
        loop {
            match BcMedia::deserialize(&mut self.buf) {
                Ok(BcMedia::Iframe(f)) => {
                    if self.es.is_none() {
                        let ext = match f.video_type {
                            VideoType::H264 => "h264",
                            VideoType::H265 => "hevc",
                        };
                        self.es = Some(std::fs::File::create(self.base.with_extension(ext))?);
                    }
                    self.es.as_mut().unwrap().write_all(&f.data)?;
                    writeln!(
                        self.index,
                        "{{\"kind\":\"I\",\"us\":{},\"bytes\":{}}}",
                        f.microseconds,
                        f.data.len()
                    )?;
                    self.video += 1;
                }
                Ok(BcMedia::Pframe(f)) => {
                    let Some(es) = self.es.as_mut() else { continue };
                    es.write_all(&f.data)?;
                    writeln!(
                        self.index,
                        "{{\"kind\":\"P\",\"us\":{},\"bytes\":{}}}",
                        f.microseconds,
                        f.data.len()
                    )?;
                    self.video += 1;
                }
                Ok(BcMedia::Aac(_) | BcMedia::Adpcm(_)) => self.audio += 1,
                Ok(_) => {}
                Err(bc::Error::NomIncomplete(_)) => break,
                Err(_) => {
                    // Resynchronise: drop a byte and try again.
                    self.errors += 1;
                    let _ = self.buf.split_to(1);
                    if self.buf.is_empty() {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}
