//! `nvrlink-probe settings`: what camera settings a device reports, and whether one can be
//! changed and put back.
//!
//! By default it only reads, and prints each section with names, accounts, addresses and
//! the like masked, so the output can be shared. With `--roundtrip` it changes one value on
//! one channel, checks that the camera took it, restores it, and checks that the whole
//! section is what it was. The original is saved first, unmasked, in `--out`.
//!
//! Of the sections that can hold a server's password (email, FTP, push) only the values known
//! to be harmless are printed, and nothing is saved.

use anyhow::{Context, Result, bail};
use bc::bc::{model::*, xml_edit};
use bc::bc_protocol::BcCamera;

use crate::{Args, connect, shared};

const SECTIONS: [(u32, &str); 24] = [
    (MSG_ID_GET_SUPPORT, "what is supported"),
    (MSG_ID_GET_MOTION_ALARM, "motion detection"),
    (MSG_ID_GET_AI_ALARM, "object detection"),
    (MSG_ID_GET_LED_STATUS, "infrared and status light"),
    (MSG_ID_GET_FLOODLIGHT, "spotlight"),
    (MSG_ID_FLOODLIGHT_TASKS_READ, "spotlight (newer)"),
    (MSG_ID_GET_ZOOM_FOCUS, "zoom and focus"),
    (MSG_ID_GET_PICTURE, "picture"),
    (MSG_ID_GET_OSD, "name and time overlay"),
    (MSG_ID_GET_COMPRESSION, "stream"),
    (MSG_ID_STREAM_INFO_LIST, "stream choices"),
    (MSG_ID_GET_RECORD_SCHEDULE, "recording schedule"),
    (MSG_ID_GET_RECORD, "recording"),
    (MSG_ID_GET_EMAIL_TASK, "email on an event"),
    (MSG_ID_GET_FTP_TASK, "FTP upload on an event"),
    (MSG_ID_GET_PUSH_TASK, "push on an event"),
    (MSG_ID_GET_AUDIO_TASK, "siren on an event"),
    (MSG_ID_GET_AUDIO_CFG, "volume"),
    (MSG_ID_GET_AUDIO_NOISE, "noise reduction"),
    (MSG_ID_GET_AUTO_FOCUS, "autofocus"),
    (MSG_ID_BATTERY_INFO, "battery"),
    (MSG_ID_GET_PIR_ALARM, "motion sensor (PIR)"),
    (MSG_ID_GET_DISKS, "disks"),
    (MSG_ID_GET_GENERAL, "time and general"),
];

pub async fn run(a: &Args, password: &str) -> Result<()> {
    let main = connect(a, password, 0).await?;
    println!("✔ signed in");
    let channels: Vec<u8> = if a.channels == "all" {
        let count = main.get_support().await.ok().and_then(|s| s.channel_num);
        (0..count.unwrap_or(1).min(64) as u8).collect()
    } else {
        shared::channels(&a.channels)?
    };
    if let Some(change) = &a.roundtrip {
        let [channel] = channels[..] else {
            bail!("--roundtrip changes one camera: give one channel with --channels");
        };
        let change = Change::parse(change)?;
        return roundtrip(a, &main.for_channel(channel).await, channel, &change).await;
    }
    for c in channels {
        println!("\n===== channel {c} =====");
        let cam = main.for_channel(c).await;
        for (id, name) in SECTIONS {
            match cam.read_setting(id).await {
                Ok(xml) => println!("--- {id} {name}\n{}", printable(id, &xml).trim()),
                Err(e) => println!("--- {id} {name}: {e}"),
            }
        }
    }
    Ok(())
}

/// One change as given to `--roundtrip`: `208/209:LedState/lightState=open`.
#[derive(Debug, PartialEq)]
struct Change {
    get: u32,
    set: u32,
    path: String,
    value: String,
}

impl Change {
    fn parse(s: &str) -> Result<Self> {
        let parsed = (|| {
            let (ids, edit) = s.split_once(':')?;
            let (get, set) = ids.split_once('/')?;
            let (path, value) = edit.split_once('=')?;
            Some(Self {
                get: get.parse().ok()?,
                set: set.parse().ok()?,
                path: path.to_owned(),
                value: value.to_owned(),
            })
        })();
        parsed.context("--roundtrip must look like 208/209:LedState/lightState=open")
    }
}

async fn roundtrip(a: &Args, cam: &BcCamera, channel: u8, c: &Change) -> Result<()> {
    let private = is_private_setting(c.get) || is_private_setting(c.set);
    if private && !harmless(c.path.rsplit('/').next().unwrap_or_default()) {
        bail!("{} is not changed: this section can hold passwords", c.path);
    }
    let before = cam.read_setting(c.get).await.context("reading")?;
    let old = xml_edit::get(&before, &c.path)
        .with_context(|| format!("the camera has no setting {}", c.path))?;
    if old == c.value {
        bail!("{} is already {old}: give another value", c.path);
    }
    if private {
        println!("  original not saved: this section can hold passwords");
    } else {
        std::fs::create_dir_all(&a.out)?;
        let file = a.out.join(format!("ch{channel}_{}_original.xml", c.get));
        std::fs::write(&file, &before).context("saving the original")?;
        println!("  original saved in {}", file.display());
    }

    let changed = cam
        .change_setting(c.get, c.set, &[(&c.path, c.value.clone())])
        .await;
    match &changed {
        Ok(_) => println!("✔ {}: {old} → {}", c.path, c.value),
        Err(e) => println!("✘ {}: {old} → {}: {e}", c.path, c.value),
    }
    // Also after a failure: the camera may have taken the change late.
    let after = cam
        .change_setting(c.get, c.set, &[(&c.path, old.clone())])
        .await
        .with_context(|| format!("NOT RESTORED: set {} back to {old} by hand", c.path))?;
    if after == before {
        println!("✔ restored: the whole section is as it was");
    } else {
        println!("! {} is {old} again, but other values differ:", c.path);
        if private {
            println!("    (not shown)");
            return changed.map(|_| ()).context("the change was not taken");
        }
        for (b, n) in before.lines().zip(after.lines()).filter(|(b, n)| b != n) {
            println!("    {} → {}", mask(b), mask(n));
        }
    }
    changed.map(|_| ()).context("the change was not taken")
}

/// The reply to message `id`, without what is private in it.
fn printable(id: u32, xml: &str) -> String {
    if is_private_setting(id) {
        outline(xml)
    } else {
        mask(xml)
    }
}

/// Values that say nothing about a server or an account.
fn harmless(name: &str) -> bool {
    [
        "channelId",
        "enable",
        "alarmType",
        "weekDay",
        "beginHour",
        "endHour",
    ]
    .contains(&name)
}

/// The elements of `xml`, with the text of the [`harmless`] ones only: in a section that can
/// hold passwords, a name this tool doesn't know may be one. Attributes are left out.
fn outline(xml: &str) -> String {
    let mut out = String::new();
    for piece in xml.split('<').skip(1) {
        // Cut short, or a `>` that isn't a tag's: nothing of it is known.
        let Some((tag, text)) = piece.split_once('>') else {
            break;
        };
        if tag.starts_with(['?', '!']) {
            continue;
        }
        let name = tag.split_whitespace().next().unwrap_or_default();
        out.push_str(&format!("<{name}>"));
        let value = text.trim();
        // A value is what follows its own start: after an end or an empty element, anything
        // but space belongs to something else.
        if !value.is_empty() {
            out.push_str(if harmless(name) { value } else { "***" });
        }
        if text.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// `xml` with the text of private elements replaced, whatever their case.
fn mask(xml: &str) -> String {
    const PRIVATE: [&str; 10] = [
        "name", "user", "pass", "mail", "uid", "ssid", "serial", "addr", "token", "server",
    ];
    const PRIVATE_EXACT: [&str; 4] = ["ip", "mac", "sn", "key"];
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some((before, tag)) = rest.split_once('<') {
        out.push_str(before);
        let Some((tag, after)) = tag.split_once('>') else {
            return out; // cut short: leave the rest out
        };
        out.push('<');
        out.push_str(tag);
        out.push('>');
        let name = tag
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or_default()
            .to_lowercase();
        let private =
            PRIVATE.iter().any(|p| name.contains(p)) || PRIVATE_EXACT.contains(&name.as_str());
        let text = &after[..after.find('<').unwrap_or(after.len())];
        if private && !text.trim().is_empty() {
            out.push_str("***");
            rest = &after[text.len()..];
        } else {
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_values_are_masked_and_settings_are_not() {
        let xml = "<body>\n<Osd version=\"1.1\">\n<channelName>Back door</channelName>\n\
                   <deviceName>\n<enable>1</enable>\n</deviceName>\n<IP>192.0.2.7</IP>\n\
                   <description>x</description>\n<uid>TEST</uid>\n<UID/>\n</Osd>\n</body>";
        let m = mask(xml);
        for secret in ["Back door", "192.0.2.7", "TEST"] {
            assert!(!m.contains(secret), "{m}");
        }
        assert!(m.contains("<channelName>***</channelName>"), "{m}");
        assert!(m.contains("<enable>1</enable>") && m.contains("<description>x<"));
        // A line on its own, as the differences are printed.
        assert_eq!(mask("<userName>ann</userName>"), "<userName>***</userName>");
    }

    #[test]
    fn of_a_section_with_passwords_only_what_is_known_is_printed() {
        let xml = "<?xml version=\"1.0\" ?>\n<body>\n<Ftp version=\"1.1\" who=\"zoe\">\n\
                   <channelId>0</channelId>\n<enable>1</enable>\n<host>192.0.2.7</host>\n\
                   <remoteDir>backdoor</remoteDir>\n<x/>\n<pw><![CDATA[hunter2]]></pw>\n\
                   </Ftp>\n</body>";
        for id in [70, 217, 219] {
            let m = printable(id, xml);
            for secret in ["192.0.2.7", "backdoor", "hunter2", "zoe"] {
                assert!(!m.contains(secret), "{m}");
            }
            assert!(m.contains("<enable>1</enable>\n<host>***</host>"), "{m}");
        }
        // Cut short in the middle of one.
        assert!(!outline("<Ftp>\n<pw>hunter2").contains("hunter2"));
        assert!(!outline("<Ftp>\n<pw hunter2").contains("hunter2"));
    }

    #[test]
    fn a_change_is_read_from_the_command_line() {
        assert_eq!(
            Change::parse("208/209:LedState/state=close").unwrap(),
            Change {
                get: 208,
                set: 209,
                path: "LedState/state".into(),
                value: "close".into()
            }
        );
        for bad in ["", "208:LedState/state=close", "208/209:state", "a/b:c=d"] {
            assert!(Change::parse(bad).is_err(), "{bad}");
        }
    }
}
