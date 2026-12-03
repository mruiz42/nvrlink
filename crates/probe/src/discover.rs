//! `nvrlink-probe discover`: which devices answer a search on the local network?
//!
//! Two searches, both broadcast on every IPv4 interface and to 255.255.255.255. Nothing
//! signs in and nothing is sent to any other network.
//! 1. **The vendor client's LAN search:** the 4 bytes `aa aa 00 00` to UDP 2000. Devices
//!    answer with a 388-byte record sent to UDP 3000 (IP, port, name, MAC, UID, …). The
//!    layout comes from community captures, so this probe checks it.
//! 2. **The BCUDP "any device" discovery** (`C2D_S`, the message the protocol crate defines
//!    but never sends) to UDP 2015 and 2018, the ports used for UID discovery.
//!
//! Addresses, names, MACs, UIDs and serials are masked unless `--show-ip` is given. Each
//! 388-byte reply is also saved, with those fields replaced by placeholders, to
//! `<out>/discover/reply-N.bin` (a test fixture for the parser).

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bc::bcudp::model::{BcUdp, UdpDiscovery};
use bc::bcudp::xml::{C2dS, PortList, UdpXml};

/// The search the vendor client and recorders broadcast.
const SEARCH: [u8; 4] = [0xaa, 0xaa, 0x00, 0x00];
const SEARCH_PORT: u16 = 2000;
const REPLY_PORT: u16 = 3000;
const REPLY_LEN: usize = 388;
const BCUDP_PORTS: [u16; 2] = [2015, 2018];

pub struct Args {
    seconds: u64,
    show_ip: bool,
    out: PathBuf,
}

pub fn parse(mut it: impl Iterator<Item = String>) -> Result<Args> {
    let mut a = Args {
        seconds: 5,
        show_ip: false,
        out: PathBuf::from("probe-out"),
    };
    while let Some(arg) = it.next() {
        let mut val = || it.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--seconds" => a.seconds = val()?.parse().context("--seconds must be a number")?,
            "--show-ip" => a.show_ip = true,
            "--out" => a.out = PathBuf::from(val()?),
            "-h" | "--help" => {
                println!(
                    "nvrlink-probe discover [--seconds 5] [--show-ip] [--out probe-out]\n\
                     Broadcasts the vendor LAN search (UDP 2000, replies on 3000) and a BCUDP\n\
                     discovery (UDP 2015/2018), and lists what answers. Addresses and names are\n\
                     masked unless --show-ip."
                );
                std::process::exit(0);
            }
            s => bail!("unknown argument {s} (see --help)"),
        }
    }
    Ok(a)
}

/// One device's answer to the LAN search, as far as the known layout goes.
struct Reply {
    flags: [u8; 8],
    mac: [u8; 6],
    ip: String,
    port: u32,
    name: String,
    mac_text: String,
    uid: String,
    serial: String,
}

/// Parse a 388-byte search reply; `None` if it isn't one.
fn parse_reply(d: &[u8]) -> Option<Reply> {
    if d.len() != REPLY_LEN || d[104..108] != SEARCH {
        return None;
    }
    let text = |r: std::ops::Range<usize>| {
        let s = &d[r];
        let end = s.iter().position(|&b| b == 0).unwrap_or(s.len());
        String::from_utf8_lossy(&s[..end]).into_owned()
    };
    Some(Reply {
        flags: d[50..58].try_into().ok()?,
        mac: d[80..86].try_into().ok()?,
        ip: text(108..128),
        port: u32::from_le_bytes(d[128..132].try_into().ok()?),
        name: text(132..164),
        mac_text: text(164..228),
        uid: text(228..292),
        serial: text(292..388),
    })
}

/// Printable text runs (3+ characters) in the parts of the reply with no known meaning.
fn unknown_texts(d: &[u8]) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for r in [0..50, 58..80, 86..104] {
        let mut start = None;
        for i in r.clone().chain([r.end]) {
            let printable = i < r.end && (0x20..0x7f).contains(&d[i]);
            match (printable, start) {
                (true, None) => start = Some(i),
                (false, Some(s)) => {
                    if i - s >= 3 {
                        out.push((s, String::from_utf8_lossy(&d[s..i]).into_owned()));
                    }
                    start = None;
                }
                _ => {}
            }
        }
    }
    out
}

/// `d` with the identifying fields replaced by placeholders (device `n`).
fn scrub(d: &[u8], n: usize) -> Vec<u8> {
    let mut d = d.to_vec();
    let mut put = |r: std::ops::Range<usize>, v: &[u8]| {
        d[r.clone()].fill(0);
        let len = v.len().min(r.len() - 1);
        d[r.start..r.start + len].copy_from_slice(&v[..len]);
    };
    let last = (10 + n).min(254) as u8;
    put(108..128, format!("192.0.2.{last}").as_bytes());
    put(132..164, format!("Device {n}").as_bytes());
    put(164..228, format!("EC:71:DB:00:00:{last:02X}").as_bytes());
    put(228..292, format!("UIDTEST{n:09}").as_bytes());
    put(292..388, format!("SERIALTEST{n:06}").as_bytes());
    // The binary MAC fills its field (no terminating NUL).
    d[80..86].copy_from_slice(&[0xec, 0x71, 0xdb, 0, 0, last]);
    d
}

fn hidden(s: &str, show: bool) -> String {
    if show {
        s.to_owned()
    } else if s.is_empty() {
        "(empty)".to_owned()
    } else {
        format!("<{} chars>", s.chars().count())
    }
}

fn broadcasts() -> Vec<Ipv4Addr> {
    let mut out = BTreeSet::from([Ipv4Addr::BROADCAST]);
    match get_if_addrs::get_if_addrs() {
        Ok(ifs) => {
            for i in ifs {
                if let get_if_addrs::IfAddr::V4(v4) = i.addr
                    && let Some(b) = v4.broadcast
                {
                    out.insert(b);
                }
            }
        }
        Err(e) => println!("  ! could not list network interfaces: {e}"),
    }
    out.into_iter().collect()
}

fn bcudp_search(port: u16) -> Result<Vec<u8>> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |d| d.subsec_nanos());
    let msg = BcUdp::Discovery(UdpDiscovery {
        tid: nanos | 1,
        payload: UdpXml::C2dS(C2dS {
            to: PortList {
                port: u32::from(port),
            },
        }),
    });
    msg.serialize(Vec::new())
        .map_err(|e| anyhow::anyhow!("serializing C2D_S: {e:?}"))
}

pub fn run(a: &Args) -> Result<()> {
    let dests = broadcasts();
    println!(
        "Searching on {} broadcast address(es) for {} s …",
        dests.len(),
        a.seconds
    );
    // Replies to the LAN search go to UDP 3000 whatever port the search came from.
    let fixed = match UdpSocket::bind(("0.0.0.0", REPLY_PORT)) {
        Ok(s) => Some(s),
        Err(e) => {
            println!(
                "  ! can't listen on UDP {REPLY_PORT} ({e}); the vendor client may be running. \
                 Listening only on a free port."
            );
            None
        }
    };
    let free = UdpSocket::bind(("0.0.0.0", 0)).context("opening a UDP socket")?;
    let free_port = free.local_addr()?.port();
    let mut socks: Vec<(&UdpSocket, &str)> = vec![(&free, "free port")];
    if let Some(s) = &fixed {
        socks.push((s, "port 3000"));
    }
    for (s, _) in &socks {
        s.set_broadcast(true)?;
        s.set_read_timeout(Some(Duration::from_millis(50)))?;
    }
    let bcudp = bcudp_search(free_port)?;

    let send_all = |round: u32| {
        for &ip in &dests {
            for (s, _) in &socks {
                if let Err(e) = s.send_to(&SEARCH, (ip, SEARCH_PORT))
                    && round == 0
                {
                    println!(
                        "  ! search to {} failed: {e}",
                        mask(SocketAddr::new(ip.into(), SEARCH_PORT), a.show_ip)
                    );
                }
            }
            for port in BCUDP_PORTS {
                let _ = free.send_to(&bcudp, (ip, port));
            }
        }
    };

    let start = Instant::now();
    let deadline = start + Duration::from_secs(a.seconds.max(1));
    let mut rounds = 0u32;
    let mut seen: BTreeSet<Vec<u8>> = BTreeSet::new();
    let mut found = 0usize;
    let mut buf = [0u8; 2048];
    while Instant::now() < deadline {
        // Search at 0, 1 and 2 s (UDP can drop a packet).
        if rounds < 3 && start.elapsed() >= Duration::from_secs(u64::from(rounds)) {
            send_all(rounds);
            rounds += 1;
        }
        for (s, which) in &socks {
            let Ok((n, from)) = s.recv_from(&mut buf) else {
                continue;
            };
            let d = &buf[..n];
            if !seen.insert(d.to_vec()) {
                continue;
            }
            let at = start.elapsed().as_millis();
            if let Some(r) = parse_reply(d) {
                found += 1;
                print_reply(found, &r, d, from, which, at, a.show_ip);
                save(&a.out, found, d);
            } else if from.port() == BCUDP_PORTS[0] || from.port() == BCUDP_PORTS[1] {
                print_bcudp(d, from, which, at, a.show_ip);
            } else if d != SEARCH {
                println!(
                    "  ? {n} bytes from {} on the {which} after {at} ms (not a known reply)",
                    mask(from, a.show_ip)
                );
            }
        }
    }
    println!(
        "{found} device(s) answered the LAN search{}.",
        if found > 0 {
            format!("; scrubbed copies in {}", a.out.join("discover").display())
        } else {
            String::new()
        }
    );
    println!(
        "Did it list every camera and recorder on this network? Is the model in any of the \
         'unknown text' lines (run with --show-ip to see them)?"
    );
    Ok(())
}

fn mask(a: SocketAddr, show: bool) -> String {
    if show {
        a.to_string()
    } else {
        format!("<address hidden>:{}", a.port())
    }
}

fn print_reply(n: usize, r: &Reply, d: &[u8], from: SocketAddr, which: &str, at: u128, show: bool) {
    let kind = match r.flags[1] {
        2 => "camera".to_owned(),
        3 => "recorder".to_owned(),
        k => format!("type {k:#04x}"),
    };
    println!(
        "✔ device {n}: {kind}, from {} on the {which} after {at} ms",
        mask(from, show)
    );
    let ip_matches = from.ip().to_string() == r.ip;
    println!(
        "    address {} (same as the sender: {ip_matches}), port {}",
        hidden(&r.ip, show),
        r.port
    );
    println!(
        "    name {}, uid {}, serial {}",
        hidden(&r.name, show),
        hidden(&r.uid, show),
        hidden(&r.serial, show)
    );
    let mac = if show {
        r.mac_text.clone()
    } else {
        format!(
            "{:02X}:{:02X}:{:02X}:xx:xx:xx",
            r.mac[0], r.mac[1], r.mac[2]
        )
    };
    println!("    mac {mac}, flags (bytes 50-57) {:02x?}", r.flags);
    for (off, t) in unknown_texts(d) {
        println!("    unknown text at byte {off}: {}", hidden(&t, show));
    }
}

fn print_bcudp(d: &[u8], from: SocketAddr, which: &str, at: u128, show: bool) {
    let what = match BcUdp::deserialize(&mut bytes::BytesMut::from(d)) {
        Ok(BcUdp::Discovery(disc)) => {
            let full = format!("{:?}", disc.payload);
            if show {
                full
            } else {
                // Just the message name: the rest can hold the UID and addresses.
                full.split(['(', ' ', '{']).next().unwrap_or("?").to_owned()
            }
        }
        Ok(other) => format!("{:?}", std::mem::discriminant(&other)),
        Err(e) => format!("unparsed ({e})"),
    };
    println!(
        "✔ BCUDP reply, {} bytes from {} on the {which} after {at} ms: {what}",
        d.len(),
        mask(from, show)
    );
}

fn save(out: &Path, n: usize, d: &[u8]) {
    let dir = out.join("discover");
    let r = std::fs::create_dir_all(&dir)
        .and_then(|()| std::fs::write(dir.join(format!("reply-{n}.bin")), scrub(d, n)));
    if let Err(e) = r {
        println!("  ! could not save reply {n}: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        let mut d = vec![0u8; REPLY_LEN];
        d[51] = 3;
        d[104..108].copy_from_slice(&SEARCH);
        d[128..132].copy_from_slice(&9000u32.to_le_bytes());
        scrub(&d, 1)
    }

    #[test]
    fn a_reply_parses_and_is_scrubbed() {
        let r = parse_reply(&sample()).expect("a reply");
        assert_eq!(r.ip, "192.0.2.11");
        assert_eq!(r.port, 9000);
        assert_eq!(r.name, "Device 1");
        assert_eq!(r.mac, [0xec, 0x71, 0xdb, 0, 0, 11]);
        assert_eq!(r.mac_text, "EC:71:DB:00:00:0B");
        assert_eq!(r.uid, "UIDTEST000000001");
        assert_eq!(r.flags[1], 3);
    }

    #[test]
    fn other_packets_are_not_replies() {
        assert!(parse_reply(&SEARCH).is_none());
        let mut d = sample();
        d[104] = 0;
        assert!(parse_reply(&d).is_none());
    }

    #[test]
    fn unknown_text_is_found() {
        let mut d = sample();
        d[10..17].copy_from_slice(b"MODEL-1");
        assert_eq!(unknown_texts(&d), vec![(10, "MODEL-1".to_owned())]);
    }

    #[test]
    fn the_bcudp_search_serializes() {
        assert!(bcudp_search(53_500).unwrap().len() > 20);
    }
}
