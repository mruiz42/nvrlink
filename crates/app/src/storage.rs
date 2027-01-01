//! The disks and cards of the signed-in devices, for Settings → Devices.
//!
//! Read when the page is opened, and again when asked. The names and units of the values
//! follow reolink_aio (MIT), which was used as a protocol reference.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bc::bc::model::MSG_ID_GET_DISKS;
use bc::bc::xml_edit;

use crate::pipeline::{self, LiveOpts, Repaint};

/// How long the device may take to answer, disks that have to wake up included.
const REPLY: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Disk,
    Card,
    /// The device doesn't say.
    Unknown,
}

/// What the device says about whether it can record on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    Ready,
    NotFormatted,
    NotMounted,
    /// The device doesn't say.
    Unknown,
}

/// A disk in a recorder, or the card in a camera.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Disk {
    pub kind: Kind,
    /// Its size and what is free on it, in MB; None when the device doesn't say.
    pub size: Option<u64>,
    pub free: Option<u64>,
    pub health: Health,
}

impl Disk {
    /// "4.0 TB, 12 % free".
    pub fn space(&self) -> String {
        let Some(size) = self.size else {
            return "size unknown".into();
        };
        match self.free {
            Some(free) => format!(
                "{}, {} % free",
                size_text(size),
                (free.min(size) * 100).div_euclid(size)
            ),
            None => size_text(size),
        }
    }

    /// What is wrong with it, if anything.
    pub fn problem(&self) -> Option<&'static str> {
        match self.health {
            Health::NotFormatted => Some("not formatted, so nothing is recorded on it"),
            Health::NotMounted => Some("not in use by the device, so nothing is recorded on it"),
            Health::Ready | Health::Unknown => None,
        }
    }
}

/// The names of `disks`, in their order: numbered only where there are several of a kind.
pub fn names(disks: &[Disk]) -> Vec<String> {
    let word = |k| match k {
        Kind::Disk => "Hard disk",
        Kind::Card => "SD card",
        Kind::Unknown => "Storage",
    };
    let of = |list: &[Disk], k| list.iter().filter(|d| d.kind == k).count();
    disks
        .iter()
        .enumerate()
        .map(|(i, d)| match of(disks, d.kind) {
            1 => word(d.kind).to_owned(),
            _ => format!("{} {}", word(d.kind), of(&disks[..=i], d.kind)),
        })
        .collect()
}

fn size_text(mb: u64) -> String {
    match mb {
        1_000_000.. => format!("{:.1} TB", mb as f64 / 1e6),
        1_000.. => format!("{:.0} GB", mb as f64 / 1e3),
        _ => format!("{mb} MB"),
    }
}

/// The disks in the device's answer.
fn parse(xml: &str) -> Vec<Disk> {
    let Some(first) = xml_edit::locate(xml, "HddInfo") else {
        return Vec::new();
    };
    (0..xml_edit::count(xml, &first))
        .map(|n| {
            let number = |name: &str| {
                xml_edit::get(xml, &format!("{first}[{n}]/{name}"))?
                    .parse()
                    .ok()
            };
            // In two parts: whole GB, and the MB beyond them.
            let space = |gb: &str, mb: &str| -> Option<u64> {
                let (gb, mb): (Option<u64>, Option<u64>) = (number(gb), number(mb));
                (gb.is_some() || mb.is_some())
                    .then(|| (gb.unwrap_or(0) * 1000).saturating_add(mb.unwrap_or(0)))
            };
            Disk {
                kind: match number("storageType") {
                    Some(1) => Kind::Disk,
                    Some(2) => Kind::Card,
                    _ => Kind::Unknown,
                },
                size: space("capacity", "capacityM").filter(|s| *s > 0),
                free: space("remainSize", "remainSizeM"),
                health: match (number("format"), number("mount")) {
                    (Some(0), _) => Health::NotFormatted,
                    (_, Some(0)) => Health::NotMounted,
                    (Some(1), Some(1)) => Health::Ready,
                    _ => Health::Unknown,
                },
            }
        })
        .collect()
}

/// What is known about one device's storage.
#[derive(Clone, Debug)]
pub enum Reading {
    Waiting,
    Is(Vec<Disk>),
    Failed(String),
}

/// Where to ask.
pub enum Source {
    Device(LiveOpts),
    /// An imaginary device (screenshots and tests), with its answer.
    Sample(&'static str),
}

impl Source {
    async fn read(&self) -> anyhow::Result<Vec<Disk>> {
        match self {
            Source::Device(o) => {
                let cam = pipeline::connect(o).await?;
                let read = cam.read_device_setting(MSG_ID_GET_DISKS);
                Ok(parse(&tokio::time::timeout(REPLY, read).await??))
            }
            Source::Sample(xml) => Ok(parse(xml)),
        }
    }
}

/// The storage of every device on the page, by the device's key prefix. Kept while the page
/// is open.
#[derive(Default)]
pub struct Storage {
    readings: HashMap<String, Arc<Mutex<Reading>>>,
}

impl Storage {
    pub fn get(&self, prefix: &str) -> Option<Reading> {
        Some(self.readings.get(prefix)?.lock().unwrap().clone())
    }

    /// Ask the device `prefix`, unless that was done already.
    pub fn read(
        &mut self,
        rt: &tokio::runtime::Handle,
        repaint: &Repaint,
        prefix: &str,
        source: impl FnOnce() -> Option<Source>,
    ) {
        if self.readings.contains_key(prefix) {
            return;
        }
        let Some(source) = source() else { return };
        let reading = Arc::new(Mutex::new(Reading::Waiting));
        self.readings.insert(prefix.to_owned(), reading.clone());
        let repaint = repaint.clone();
        rt.spawn(async move {
            let got = match source.read().await {
                Ok(disks) => Reading::Is(disks),
                Err(e) => {
                    log::debug!("storage: {e:#}");
                    Reading::Failed(format!("{e:#}"))
                }
            };
            *reading.lock().unwrap() = got;
            repaint();
        });
    }

    /// Ask the device again.
    pub fn forget(&mut self, prefix: &str) {
        self.readings.remove(prefix);
    }

    /// Keep only the devices that `keep` names: one that signs in again is asked again.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.readings.retain(|p, _| keep(p));
    }
}

/// The imaginary devices' answers: a recorder with two disks, one of them new, and a camera
/// with a card.
pub fn sample(recorder: bool) -> Source {
    Source::Sample(if recorder { RECORDER } else { CAMERA })
}

const RECORDER: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<body>\n\
    <HddInfoList version=\"1.1\">\n\
    <HddInfo>\n<number>0</number>\n<capacity>4000</capacity>\n<capacityM>787</capacityM>\n\
    <remainSize>481</remainSize>\n<remainSizeM>20</remainSizeM>\n<format>1</format>\n\
    <mount>1</mount>\n<storageType>1</storageType>\n</HddInfo>\n\
    <HddInfo>\n<number>1</number>\n<capacity>2000</capacity>\n<capacityM>398</capacityM>\n\
    <remainSize>0</remainSize>\n<remainSizeM>0</remainSizeM>\n<format>0</format>\n\
    <mount>0</mount>\n<storageType>1</storageType>\n</HddInfo>\n\
    </HddInfoList>\n</body>\n";
const CAMERA: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<body>\n\
    <HddInfoList version=\"1.1\">\n\
    <HddInfo>\n<number>0</number>\n<capacity>119</capacity>\n<capacityM>72</capacityM>\n\
    <remainSize>0</remainSize>\n<remainSizeM>512</remainSizeM>\n<format>1</format>\n\
    <mount>1</mount>\n<storageType>2</storageType>\n</HddInfo>\n\
    </HddInfoList>\n</body>\n";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recorders_disks_are_read() {
        let disks = parse(RECORDER);
        assert_eq!(disks.len(), 2);
        assert_eq!(disks[0].size, Some(4_000_787));
        assert_eq!(disks[0].space(), "4.0 TB, 12 % free");
        assert_eq!(disks[0].problem(), None);
        assert_eq!(disks[1].health, Health::NotFormatted);
        assert!(disks[1].problem().is_some());
        assert_eq!(names(&disks), ["Hard disk 1", "Hard disk 2"]);
    }

    #[test]
    fn a_cameras_card_is_read() {
        let disks = parse(CAMERA);
        assert_eq!(names(&disks), ["SD card"]);
        // A full card is normal: cameras record over the oldest footage.
        assert_eq!(disks[0].space(), "119 GB, 0 % free");
        assert_eq!(disks[0].problem(), None);
    }

    #[test]
    fn nothing_is_made_up_for_what_the_device_leaves_out() {
        assert!(parse("<body>\n<HddInfoList version=\"1.1\" />\n</body>").is_empty());
        assert!(parse("").is_empty());
        let bare =
            parse("<body><HddInfoList><HddInfo><number>0</number></HddInfo></HddInfoList></body>");
        assert_eq!(
            bare,
            [Disk {
                kind: Kind::Unknown,
                size: None,
                free: None,
                health: Health::Unknown
            }]
        );
        assert_eq!(bare[0].space(), "size unknown");
        assert_eq!(bare[0].problem(), None);
        // A size of nothing isn't divided by; more free than there is isn't over 100 %.
        let odd = |size, free| Disk {
            size,
            free,
            ..bare[0].clone()
        };
        assert_eq!(
            parse("<b><HddInfo><capacity>0</capacity></HddInfo></b>")[0].size,
            None
        );
        assert_eq!(odd(Some(1000), Some(2000)).space(), "1 GB, 100 % free");
        assert_eq!(odd(Some(64_000), None).space(), "64 GB");
    }

    #[tokio::test]
    async fn a_device_is_asked_once_until_told_otherwise() {
        let rt = tokio::runtime::Handle::current();
        let repaint: Repaint = Arc::new(|| {});
        let mut s = Storage::default();
        s.read(&rt, &repaint, "nvr/", || Some(sample(true)));
        s.read(&rt, &repaint, "nvr/", || panic!("asked again"));
        for _ in 0..400 {
            if let Some(Reading::Is(d)) = s.get("nvr/") {
                assert_eq!(d.len(), 2);
                s.forget("nvr/");
                assert!(s.get("nvr/").is_none());
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("no answer");
    }
}
