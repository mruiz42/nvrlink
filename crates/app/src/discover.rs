//! Finding cameras and recorders on the local network, for the Add device window.
//!
//! Two ways, both run in the background and never sign in to anything:
//! - **Search** (on opening the window, and Refresh): the vendor client's LAN search, the
//!   4 bytes `aa aa 00 00` broadcast to UDP 2000 on every interface and 255.255.255.255.
//!   Devices answer with a 388-byte record sent to UDP 3000 (name, address, port, type).
//!   The layout comes from community captures (two independent sources agree), not from
//!   vendor docs, so a reply that doesn't fit is ignored rather than guessed at.
//! - **Scan this network** (a button): a TCP connect to port 9000 on every address of the
//!   computer's /24 networks. It only shows that something listens there; the name needs
//!   a sign-in, which discovery never does. The connection is closed at once.
//!
//! `NVRLINK_FAKE_DISCOVERY=1` replaces both with fixed 192.0.2.x entries and touches no
//! network, and opens the Add device window at start (for screenshots with `--file`).

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::Duration;

use tokio::net::{TcpStream, UdpSocket};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{Instant, sleep_until, timeout};

use crate::pipeline::Repaint;

/// The search the vendor client and recorders broadcast.
const SEARCH: [u8; 4] = [0xaa, 0xaa, 0x00, 0x00];
const SEARCH_PORT: u16 = 2000;
/// Devices answer the search on this port, whatever port it came from.
const REPLY_PORT: u16 = 3000;
const REPLY_LEN: usize = 388;
/// Searches sent (UDP can drop a packet), `SEARCH_EVERY` apart: three over 2 s.
const SEARCH_ROUNDS: u32 = 3;
const SEARCH_EVERY: Duration = Duration::from_secs(1);
/// How long to listen for answers after the first search.
const LISTEN_FOR: Duration = Duration::from_secs(4);
/// The device port the scan tries (the vendor protocol's default).
pub const DEFAULT_PORT: u16 = 9000;
/// Connects in flight at once, and how long each may take. A device on the LAN accepts
/// within a few milliseconds; 300 ms leaves room for a busy Wi-Fi link.
const SCAN_PARALLEL: usize = 64;
const SCAN_TIMEOUT: Duration = Duration::from_millis(300);
/// Most /24 networks scanned. A computer with many virtual interfaces (VMs, containers)
/// would otherwise scan for a long time; the real LAN is usually listed first.
const MAX_SCAN_NETS: usize = 8;
/// Set to "1" to show fixed fake devices instead of searching.
const FAKE_ENV: &str = "NVRLINK_FAKE_DISCOVERY";

/// What a found device says it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Camera,
    Recorder,
    /// Found by the scan, or a type byte with no known meaning.
    Unknown,
}

/// A device found on the network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub host: Ipv4Addr,
    pub port: u16,
    /// Empty when found by the scan only.
    pub name: String,
    pub kind: Kind,
    /// Answered the LAN search (so name and type come from the device itself).
    pub searched: bool,
}

impl Found {
    /// "Front door · 192.0.2.20 · camera", or "Device at 192.0.2.20" from the scan.
    pub fn label(&self) -> String {
        let addr = if self.port == DEFAULT_PORT {
            self.host.to_string()
        } else {
            format!("{}:{}", self.host, self.port)
        };
        let kind = match self.kind {
            Kind::Camera => Some("camera"),
            Kind::Recorder => Some("recorder"),
            Kind::Unknown => None,
        };
        match (self.name.is_empty(), kind) {
            (true, None) => format!("Device at {addr}"),
            (true, Some(k)) => format!("{addr} · {k}"),
            (false, None) => format!("{} · {addr}", self.name),
            (false, Some(k)) => format!("{} · {addr} · {k}", self.name),
        }
    }
}

/// Parse a 388-byte search reply; `None` if it isn't one. `from` is the sender, used when
/// the address in the reply is missing or unreadable.
///
/// Layout (bytes): 51 type (2 camera, 3 recorder), 104-107 echo of the search, 108-127 IP
/// as text, 128-131 port (u32 LE), 132-163 name. The rest (MAC, UID, serial) isn't needed.
pub fn parse_reply(d: &[u8], from: Ipv4Addr) -> Option<Found> {
    if d.len() != REPLY_LEN || d[104..108] != SEARCH {
        return None;
    }
    let text = |r: std::ops::Range<usize>| {
        let s = &d[r];
        let end = s.iter().position(|&b| b == 0).unwrap_or(s.len());
        // The name is shown in the UI: drop control characters a broken or hostile
        // device could send.
        String::from_utf8_lossy(&s[..end])
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .trim()
            .to_owned()
    };
    // The device's own idea of its address, as the vendor client shows it.
    let host = text(108..128)
        .parse::<Ipv4Addr>()
        .ok()
        .filter(|ip| !ip.is_unspecified() && !ip.is_broadcast())
        .unwrap_or(from);
    let port = u32::from_le_bytes(d[128..132].try_into().ok()?);
    let port = u16::try_from(port)
        .ok()
        .filter(|&p| p != 0)
        .unwrap_or(DEFAULT_PORT);
    let kind = match d[51] {
        2 => Kind::Camera,
        3 => Kind::Recorder,
        _ => Kind::Unknown,
    };
    Some(Found {
        host,
        port,
        name: text(132..164),
        kind,
        searched: true,
    })
}

/// Add `f` to `list`, one entry per address, sorted by address. What a device said about
/// itself (the search) wins over the scan, which only knows the address is open.
pub fn merge(list: &mut Vec<Found>, f: Found) {
    match list.iter_mut().find(|e| e.host == f.host) {
        Some(e) if f.searched || !e.searched => *e = f,
        Some(_) => {}
        None => {
            list.push(f);
            list.sort_by_key(|e| u32::from(e.host));
        }
    }
}

/// The addresses to scan: every host of the /24 around each of `own` (the computer's
/// IPv4 addresses), at most `MAX_SCAN_NETS` networks, without the computer itself.
/// Loopback addresses are skipped; .0 and .255 are never hosts on a /24.
pub fn scan_targets(own: &[Ipv4Addr]) -> Vec<Ipv4Addr> {
    let mut nets: Vec<[u8; 3]> = Vec::new();
    for ip in own
        .iter()
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
    {
        let [a, b, c, _] = ip.octets();
        if !nets.contains(&[a, b, c]) && nets.len() < MAX_SCAN_NETS {
            nets.push([a, b, c]);
        }
    }
    nets.iter()
        .flat_map(|&[a, b, c]| (1..=254).map(move |d| Ipv4Addr::new(a, b, c, d)))
        .filter(|ip| !own.contains(ip))
        .collect()
}

/// Largest network the range scan takes: a /22 (1022 hosts, a few seconds).
const MIN_RANGE_PREFIX: u8 = 22;

/// The hosts of a network typed for the scan, for devices on another network than this
/// computer's (the search's broadcast stays on the local one; a connect is routed).
/// Takes `192.0.2.0/24` (/22 to /32), `192.0.2`, `192.0.2.*` or `192.0.2.x`, or an
/// address, meaning its /24. Network and broadcast addresses are left out below /31.
pub fn parse_range(text: &str) -> Result<Vec<Ipv4Addr>, String> {
    let text = text.trim();
    let bad = || format!("\"{text}\" isn't a network: write e.g. 192.0.2.0/24 or 192.0.2.*");
    let (addr, prefix) = match text.split_once('/') {
        Some((a, p)) => (a.trim(), p.trim().parse::<u8>().map_err(|_| bad())?),
        None => (text, 24),
    };
    let addr = addr
        .strip_suffix(".*")
        .or_else(|| addr.strip_suffix(".x"))
        .unwrap_or(addr);
    let parts: Vec<&str> = addr.split('.').collect();
    let mut octets = [0u8; 4];
    if !(3..=4).contains(&parts.len()) || (parts.len() == 3 && prefix != 24) {
        return Err(bad());
    }
    for (o, p) in octets.iter_mut().zip(&parts) {
        *o = p.parse().map_err(|_| bad())?;
    }
    if prefix > 32 {
        return Err(bad());
    }
    if prefix < MIN_RANGE_PREFIX {
        return Err(format!(
            "/{prefix} is too big to scan; use /{MIN_RANGE_PREFIX} or smaller (e.g. /24)"
        ));
    }
    // In u64: a network at the top of the address space (255.255.255.0/24) ends past
    // u32::MAX.
    let size = 1u64 << (32 - prefix);
    let net = u64::from(u32::from(Ipv4Addr::from(octets))) & !(size - 1);
    let (first, end) = if size <= 2 {
        (net, net + size)
    } else {
        (net + 1, net + size - 1)
    };
    // Every value is below 2^32: `net + size` is at most 2^32 and `end` is exclusive.
    Ok((first..end).map(|n| Ipv4Addr::from(n as u32)).collect())
}

/// `NVRLINK_FAKE_DISCOVERY=1`: fake devices, no network.
pub fn fake_enabled() -> bool {
    std::env::var(FAKE_ENV).is_ok_and(|v| v == "1")
}

/// The fixed devices `NVRLINK_FAKE_DISCOVERY` shows: a recorder and a camera that answer
/// the search, and (from the scan) one more address plus the recorder again.
fn fake(scan: bool) -> Vec<Found> {
    let dev = |last, name: &str, kind, searched| Found {
        host: Ipv4Addr::new(192, 0, 2, last),
        port: DEFAULT_PORT,
        name: name.to_owned(),
        kind,
        searched,
    };
    if scan {
        vec![
            dev(10, "", Kind::Unknown, false),
            dev(30, "", Kind::Unknown, false),
        ]
    } else {
        vec![
            dev(10, "Recorder", Kind::Recorder, true),
            dev(20, "Front door", Kind::Camera, true),
        ]
    }
}

/// Which background job a message is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    Search,
    Scan,
}

enum Event {
    Found(Found),
    /// The job ended; `Some` says why it couldn't run (shown under the list).
    Done(Job, Option<String>),
}

/// Background search and scan for the Add device window, and what they found. Dropping
/// it stops any job still running.
pub struct Finder {
    found: Vec<Found>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    rt: tokio::runtime::Handle,
    repaint: Repaint,
    searching: Option<AbortHandle>,
    scanning: Option<AbortHandle>,
    /// Why the last search or scan failed.
    problem: Option<String>,
    fake: bool,
}

impl Finder {
    /// Start the LAN search right away. `fake`: the fixed 192.0.2.x devices and no network
    /// (`NVRLINK_FAKE_DISCOVERY`, or `NVRLINK_FAKE_DEVICES`).
    pub fn start(rt: &tokio::runtime::Handle, repaint: Repaint, fake: bool) -> Self {
        let (tx, rx) = channel();
        let mut f = Self {
            found: Vec::new(),
            tx,
            rx,
            rt: rt.clone(),
            repaint,
            searching: None,
            scanning: None,
            problem: None,
            fake,
        };
        f.search();
        f
    }

    /// Devices found so far, sorted by address.
    pub fn found(&self) -> &[Found] {
        &self.found
    }

    pub fn searching(&self) -> bool {
        self.searching.is_some()
    }

    pub fn scanning(&self) -> bool {
        self.scanning.is_some()
    }

    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    /// Search again (Refresh). Earlier results stay; the search updates them.
    pub fn search(&mut self) {
        if self.searching.is_some() {
            return;
        }
        self.problem = None;
        self.searching = Some(self.spawn(Job::Search, None));
    }

    /// Start the port-9000 scan: of `hosts` (a typed range, [`parse_range`]), or of the
    /// computer's own /24s when None.
    pub fn scan(&mut self, hosts: Option<Vec<Ipv4Addr>>) {
        if self.scanning.is_some() {
            return;
        }
        self.problem = None;
        self.scanning = Some(self.spawn(Job::Scan, hosts));
    }

    fn spawn(&self, job: Job, hosts: Option<Vec<Ipv4Addr>>) -> AbortHandle {
        let tx = self.tx.clone();
        let repaint = self.repaint.clone();
        let use_fake = self.fake;
        self.rt
            .spawn(async move {
                let send = |e: Event| {
                    // The window may have closed; nothing left to tell.
                    let _ = tx.send(e);
                    repaint();
                };
                let res = if use_fake {
                    fake(job == Job::Scan)
                        .into_iter()
                        .for_each(|f| send(Event::Found(f)));
                    Ok(())
                } else {
                    match job {
                        Job::Search => search(&send).await,
                        Job::Scan => scan(&send, hosts).await,
                    }
                };
                send(Event::Done(job, res.err()));
            })
            .abort_handle()
    }

    /// Take in what the background jobs found since the last frame.
    pub fn poll(&mut self) {
        loop {
            match self.rx.try_recv() {
                Ok(Event::Found(f)) => merge(&mut self.found, f),
                Ok(Event::Done(job, problem)) => {
                    match job {
                        Job::Search => self.searching = None,
                        Job::Scan => self.scanning = None,
                    }
                    if let Some(p) = problem {
                        log::warn!("network discovery: {p}");
                        self.problem = Some(p);
                    }
                }
                // `self.tx` keeps the channel open, so it never disconnects.
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
    }
}

impl Drop for Finder {
    fn drop(&mut self) {
        for h in [&self.searching, &self.scanning].into_iter().flatten() {
            h.abort();
        }
    }
}

/// The computer's IPv4 interface addresses and their broadcast addresses.
fn interfaces() -> Result<Vec<(Ipv4Addr, Option<Ipv4Addr>)>, String> {
    let ifs = get_if_addrs::get_if_addrs()
        .map_err(|e| format!("Couldn't list the network interfaces ({e})"))?;
    Ok(ifs
        .into_iter()
        .filter_map(|i| match i.addr {
            get_if_addrs::IfAddr::V4(v4) => Some((v4.ip, v4.broadcast)),
            get_if_addrs::IfAddr::V6(_) => None,
        })
        .collect())
}

async fn bind_broadcast(port: u16) -> std::io::Result<UdpSocket> {
    let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).await?;
    s.set_broadcast(true)?;
    Ok(s)
}

/// Wait for a datagram on `s`, or forever without a socket.
async fn recv_on(s: Option<&UdpSocket>, buf: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
    match s {
        Some(s) => s.recv_from(buf).await,
        None => std::future::pending().await,
    }
}

/// The LAN search: broadcast, then report each device that answers.
async fn search(send: &(impl Fn(Event) + Sync)) -> Result<(), String> {
    let mut dests = BTreeSet::from([Ipv4Addr::BROADCAST]);
    dests.extend(interfaces()?.into_iter().filter_map(|(_, b)| b));
    // Answers go to UDP 3000. That port is taken when the vendor client runs on this
    // computer; a free port still catches devices that answer the sender instead.
    let fixed = match bind_broadcast(REPLY_PORT).await {
        Ok(s) => Some(s),
        Err(e) => {
            log::info!("discovery: can't listen on UDP {REPLY_PORT} ({e}); using a free port");
            None
        }
    };
    let free = bind_broadcast(0)
        .await
        .map_err(|e| format!("Couldn't open a network socket ({e})"))?;

    let start = Instant::now();
    let deadline = start + LISTEN_FOR;
    let (mut rounds, mut sent) = (0u32, 0usize);
    let mut last_err = None;
    let (mut b1, mut b2) = ([0u8; 2048], [0u8; 2048]);
    loop {
        if rounds < SEARCH_ROUNDS && Instant::now() >= start + SEARCH_EVERY * rounds {
            for &ip in &dests {
                for s in [Some(&free), fixed.as_ref()].into_iter().flatten() {
                    // One interface refusing a broadcast (no route, a VPN) is normal; it
                    // only matters if every send fails.
                    match s.send_to(&SEARCH, (ip, SEARCH_PORT)).await {
                        Ok(_) => sent += 1,
                        Err(e) => last_err = Some(e),
                    }
                }
            }
            rounds += 1;
            if sent == 0 {
                let e = last_err.map_or_else(String::new, |e| format!(" ({e})"));
                return Err(format!("Couldn't send the network search{e}"));
            }
        }
        let wake = if rounds < SEARCH_ROUNDS {
            (start + SEARCH_EVERY * rounds).min(deadline)
        } else {
            deadline
        };
        let got = tokio::select! {
            r = free.recv_from(&mut b1) => r.map(|(n, a)| (b1[..n].to_vec(), a)),
            r = recv_on(fixed.as_ref(), &mut b2) => r.map(|(n, a)| (b2[..n].to_vec(), a)),
            () = sleep_until(wake) => {
                if wake >= deadline {
                    return Ok(());
                }
                continue;
            }
        };
        match got {
            Ok((d, SocketAddr::V4(from))) => {
                if let Some(f) = parse_reply(&d, *from.ip()) {
                    send(Event::Found(f));
                }
            }
            Ok(_) => {}
            // E.g. an ICMP "port unreachable" from an earlier send, reported on Windows.
            Err(e) => log::debug!("discovery: receive failed: {e}"),
        }
    }
}

/// The port-9000 scan of the local /24s.
async fn scan(send: &(impl Fn(Event) + Sync), hosts: Option<Vec<Ipv4Addr>>) -> Result<(), String> {
    let targets = match hosts {
        Some(h) => h,
        None => {
            let own: Vec<Ipv4Addr> = interfaces()?.into_iter().map(|(ip, _)| ip).collect();
            let targets = scan_targets(&own);
            if targets.is_empty() {
                return Err("This computer has no local network to scan".into());
            }
            targets
        }
    };
    let mut set = JoinSet::new();
    let report = |r: Result<Option<Ipv4Addr>, tokio::task::JoinError>| {
        if let Ok(Some(host)) = r {
            send(Event::Found(Found {
                host,
                port: DEFAULT_PORT,
                name: String::new(),
                kind: Kind::Unknown,
                searched: false,
            }));
        }
    };
    for ip in targets {
        if set.len() >= SCAN_PARALLEL
            && let Some(r) = set.join_next().await
        {
            report(r);
        }
        set.spawn(async move {
            let addr = SocketAddr::new(IpAddr::V4(ip), DEFAULT_PORT);
            // Connected means something listens; the stream is dropped (closed) at once.
            matches!(
                timeout(SCAN_TIMEOUT, TcpStream::connect(addr)).await,
                Ok(Ok(_))
            )
            .then_some(ip)
        });
    }
    while let Some(r) = set.join_next().await {
        report(r);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reply laid out as captured, with placeholder identity fields (no real device).
    fn fixture(kind: u8, ip: &str, port: u32, name: &str) -> Vec<u8> {
        let mut d = vec![0u8; REPLY_LEN];
        let mut put = |at: usize, v: &[u8]| d[at..at + v.len()].copy_from_slice(v);
        put(51, &[kind]);
        put(80, &[0xec, 0x71, 0xdb, 0, 0, 0x0b]);
        put(104, &SEARCH);
        put(108, ip.as_bytes());
        put(128, &port.to_le_bytes());
        put(132, name.as_bytes());
        put(164, b"EC:71:DB:00:00:0B");
        put(228, b"UIDTEST000000001");
        put(292, b"SERIALTEST000001");
        d
    }

    const SENDER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 99);

    #[test]
    fn a_reply_gives_name_address_port_and_type() {
        let f = parse_reply(&fixture(3, "192.0.2.11", 9000, "Device 1"), SENDER).unwrap();
        assert_eq!(f.host, Ipv4Addr::new(192, 0, 2, 11));
        assert_eq!(f.port, 9000);
        assert_eq!(f.name, "Device 1");
        assert_eq!(f.kind, Kind::Recorder);
        assert!(f.searched);
        assert_eq!(f.label(), "Device 1 · 192.0.2.11 · recorder");
        let f = parse_reply(&fixture(2, "192.0.2.12", 9001, "Cam"), SENDER).unwrap();
        assert_eq!(f.kind, Kind::Camera);
        assert_eq!(f.label(), "Cam · 192.0.2.12:9001 · camera");
    }

    #[test]
    fn odd_fields_fall_back_safely() {
        // No readable address: the sender's. Port out of range: the default. A name with
        // control characters: shown without them. Unknown type: no type shown.
        let f = parse_reply(&fixture(7, "not-an-ip", 70_000, "a\x1b[2Jb "), SENDER).unwrap();
        assert_eq!(f.host, SENDER);
        assert_eq!(f.port, DEFAULT_PORT);
        assert_eq!(f.name, "a[2Jb");
        assert_eq!(f.kind, Kind::Unknown);
        let f = parse_reply(&fixture(2, "0.0.0.0", 0, ""), SENDER).unwrap();
        assert_eq!(f.host, SENDER);
        assert_eq!(f.port, DEFAULT_PORT);
        assert_eq!(f.label(), "192.0.2.99 · camera");
    }

    #[test]
    fn other_packets_are_not_replies() {
        assert!(parse_reply(&SEARCH, SENDER).is_none());
        let mut d = fixture(3, "192.0.2.11", 9000, "x");
        d[104] = 0;
        assert!(parse_reply(&d, SENDER).is_none());
        let mut d = fixture(3, "192.0.2.11", 9000, "x");
        d.push(0);
        assert!(parse_reply(&d, SENDER).is_none());
    }

    #[test]
    fn search_and_scan_results_merge_by_address() {
        let mut list = Vec::new();
        for f in fake(true) {
            merge(&mut list, f);
        }
        for f in fake(false) {
            merge(&mut list, f);
        }
        // The scan found .10 again after the search: the search's details stay.
        for f in fake(true) {
            merge(&mut list, f);
        }
        let labels: Vec<String> = list.iter().map(Found::label).collect();
        assert_eq!(
            labels,
            [
                "Recorder · 192.0.2.10 · recorder",
                "Front door · 192.0.2.20 · camera",
                "Device at 192.0.2.30",
            ]
        );
        // A later search answer updates the entry (a renamed device).
        let mut renamed = fake(false)[1].clone();
        renamed.name = "Back door".into();
        merge(&mut list, renamed);
        assert_eq!(list.len(), 3);
        assert_eq!(list[1].name, "Back door");
    }

    #[test]
    fn parse_range_takes_the_usual_ways_of_writing_a_network() {
        let net24: Vec<Ipv4Addr> = (1..=254).map(|d| Ipv4Addr::new(192, 0, 2, d)).collect();
        for text in [
            "192.0.2.0/24",
            " 192.0.2.0 / 24 ",
            "192.0.2",
            "192.0.2.*",
            "192.0.2.x",
            "192.0.2.77",
            "192.0.2.77/24",
        ] {
            assert_eq!(parse_range(text).unwrap(), net24, "{text}");
        }
        assert_eq!(parse_range("192.0.2.0/22").unwrap().len(), 1022);
        assert_eq!(
            parse_range("192.0.2.9/32").unwrap(),
            vec![Ipv4Addr::new(192, 0, 2, 9)]
        );
        assert_eq!(parse_range("192.0.2.8/30").unwrap().len(), 2);
        assert_eq!(parse_range("192.0.2.8/31").unwrap().len(), 2);
        // The top of the address space doesn't overflow.
        assert_eq!(parse_range("255.255.255.0/24").unwrap().len(), 254);
        assert_eq!(
            parse_range("255.255.255.255/32").unwrap(),
            vec![Ipv4Addr::BROADCAST]
        );
        for bad in [
            "",
            "hello",
            "192.0.2.0/21",
            "192.0.2.0/33",
            "192.0.2/16",
            "300.0.2.0/24",
            "192.0.2.0/x",
        ] {
            assert!(parse_range(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn scan_targets_cover_each_local_24_once() {
        let a = Ipv4Addr::new(192, 0, 2, 5);
        let b = Ipv4Addr::new(192, 0, 2, 6);
        let t = scan_targets(&[a, b, Ipv4Addr::LOCALHOST]);
        // .1 to .254, without the computer's own two addresses.
        assert_eq!(t.len(), 252);
        assert_eq!(t.first(), Some(&Ipv4Addr::new(192, 0, 2, 1)));
        assert_eq!(t.last(), Some(&Ipv4Addr::new(192, 0, 2, 254)));
        assert!(!t.contains(&a) && !t.contains(&b));
        assert!(scan_targets(&[Ipv4Addr::LOCALHOST]).is_empty());
        // Two networks; never more than MAX_SCAN_NETS.
        let two = scan_targets(&[a, Ipv4Addr::new(198, 51, 100, 7)]);
        assert_eq!(two.len(), 2 * 253);
        let many: Vec<Ipv4Addr> = (0..20).map(|c| Ipv4Addr::new(10, 0, c, 1)).collect();
        assert_eq!(scan_targets(&many).len(), MAX_SCAN_NETS * 253);
    }
}
