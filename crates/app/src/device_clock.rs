//! The clocks of the signed-in devices, for Settings → Devices.
//!
//! A clock is read when the page is opened and runs on here from that reading. Setting it
//! changes only the date and time: the device keeps its zone, its daylight saving and how it
//! writes the time, and shows the right time *of its own zone*. Messages and fields follow
//! reolink_aio (MIT), which was used as a protocol reference.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bc::bc::model::{MSG_ID_GET_GENERAL, MSG_ID_SET_GENERAL};
use bc::bc::xml::Dst;
use bc::bc::xml_edit;
use bc::bc_protocol::{BcCamera, Error};

use crate::clock;
use crate::pipeline::{self, CLOCK_SLACK, LiveOpts, Repaint};

/// How long the device may take to answer.
const REPLY: Duration = Duration::from_secs(10);
/// Differences up to this don't count, in seconds: the answer takes a moment too.
const CLOSE: i64 = 5;
/// A bigger jump than this is asked about first, in seconds.
const SMALL_JUMP: i64 = 60;
/// A clock this close to the time here, in seconds, may have been set by hand to it: its
/// drift, and the hour when daylight saving began or ended since.
const BY_HAND: i64 = 3600 + CLOCK_SLACK;
/// When to look whether the clock was set, in seconds after the last look.
const READ_BACK: [u64; 3] = [0, 1, 2];

/// What a device's clock said, and what it should say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clock {
    /// The zone set in the device, without daylight saving: seconds east of UTC.
    zone: i64,
    /// What it should be ahead of UTC now, daylight saving included.
    offset: i64,
    /// How far it is ahead of that; negative when it is behind.
    ahead: i64,
    /// The signed-in user may only look.
    pub view_only: bool,
}

impl Clock {
    /// Judge a clock that shows `shown` in the zone `zone` at the Unix time `unix`.
    /// `computer` is this computer's UTC offset. Without `dst` the device didn't tell its
    /// daylight saving.
    fn judge(zone: i64, dst: Option<&Dst>, shown: i64, unix: i64, computer: i64) -> Self {
        let shows = |offset: i64| (shown - unix - offset).abs() <= CLOCK_SLACK;
        let summer = zone + 3600;
        let own = match dst.and_then(|d| d.seconds_at(unix + zone)) {
            Some(added) => zone + added,
            // Not known: an hour more, on it or on this computer, is daylight saving.
            None if !shows(zone) && (shows(summer) || computer == summer) => summer,
            None => zone,
        };
        // Set by hand to the time here, in a device whose zone was never set: that is the
        // time its user wants. Recordings are found by it too (see `choose_offset`).
        let off = |offset: i64| (shown - unix - offset).abs();
        let by_hand = off(computer) <= BY_HAND && off(computer) < off(own);
        let offset = if by_hand { computer } else { own };
        Self {
            zone,
            offset,
            ahead: shown - unix - offset,
            view_only: false,
        }
    }

    /// What it shows at the Unix time `unix`.
    fn shows_at(&self, unix: i64) -> i64 {
        unix + self.offset + self.ahead
    }

    /// "1 Jan 2027, 14:03:12", now.
    pub fn text(&self) -> String {
        date_time(self.shows_at(clock::now_local(0)))
    }

    /// The zone it shows the time of: "UTC+1".
    pub fn zone_text(&self) -> String {
        zone_text(self.offset)
    }

    /// The zone of this computer, when that is another.
    pub fn computer_zone(&self) -> Option<String> {
        let computer = clock::computer_offset();
        (computer != self.offset).then(|| zone_text(computer))
    }

    /// The zone set in it, when what it shows isn't the time there, with or without
    /// daylight saving.
    pub fn wrong_zone(&self) -> Option<String> {
        (![0, 3600].contains(&(self.offset - self.zone))).then(|| zone_text(self.zone))
    }

    /// "12 min behind", if it is more than a few seconds off.
    pub fn off_by(&self) -> Option<String> {
        let way = if self.ahead > 0 { "ahead" } else { "behind" };
        (self.ahead.abs() > CLOSE).then(|| format!("{} {way}", length(self.ahead)))
    }

    /// How far setting it moves it, when that is to be asked about first.
    pub fn big_jump(&self) -> Option<Jump> {
        (self.ahead.abs() > SMALL_JUMP).then_some(Jump {
            by: -self.ahead,
            offset: self.offset,
        })
    }
}

/// A clock that is to be set, when that is asked about first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Jump {
    /// How many seconds it goes forward; negative for back.
    pub by: i64,
    /// What it will be ahead of UTC.
    pub offset: i64,
}

/// What `jump` does, for the question before it. `computer` is this computer's UTC offset.
pub fn jump_text(jump: Jump, computer: i64) -> String {
    let by = length(jump.by);
    let clock = |offset| {
        let time = clock::hms(clock::now_local(offset));
        format!("{} ({})", &time[..5], zone_text(offset))
    };
    let mut then = format!("It will show {}", clock(jump.offset));
    if jump.offset != computer {
        then += &format!(", while it is {} here", clock(computer));
    }
    if jump.by > 0 {
        format!(
            "{then}. That is {by} forward. The timeline will have a gap that long: no recording \
             carries the times it skips."
        )
    } else {
        format!(
            "{then}. That is {by} back. The times since then come a second time, so recordings \
             will overlap in the timeline."
        )
    }
}

/// A length of time in its two biggest units: "1 h 5 min".
fn length(secs: i64) -> String {
    let s = secs.abs();
    let (big, small) = match s {
        86_400.. => ((s / 86_400, "d"), (s / 3600 % 24, "h")),
        3600.. => ((s / 3600, "h"), (s / 60 % 60, "min")),
        60.. => ((s / 60, "min"), (s % 60, "s")),
        _ => ((s, "s"), (0, "")),
    };
    match small.0 {
        0 => format!("{} {}", big.0, big.1),
        n => format!("{} {} {n} {}", big.0, big.1, small.1),
    }
}

fn zone_text(offset: i64) -> String {
    let sign = if offset < 0 { '−' } else { '+' };
    let minutes = offset.abs() / 60;
    match (minutes / 60, minutes % 60) {
        (0, 0) => "UTC".into(),
        (h, 0) => format!("UTC{sign}{h}"),
        (h, m) => format!("UTC{sign}{h}:{m:02}"),
    }
}

fn date_time(local: i64) -> String {
    let d = clock::Day::from_local(local);
    let month = &crate::playback::MONTHS[usize::from(d.month) - 1][..3];
    format!("{} {month} {}, {}", d.day, d.year, clock::hms(local))
}

/// The zone (seconds east of UTC) and the time shown in the device's answer.
fn parse(xml: &str) -> Option<(i64, i64)> {
    let number = |name: &str| -> Option<i64> {
        xml_edit::get(xml, &format!("SystemGeneral/{name}"))?
            .parse()
            .ok()
    };
    let within = |name: &str, lo: i64, hi: i64| number(name).filter(|n| (lo..=hi).contains(n));
    let year = within("year", 1970, 9999)? as i32;
    let month = within("month", 1, 12)? as u8;
    let day = within("day", 1, clock::days_in_month(year, month).into())? as u8;
    let time = within("hour", 0, 23)? * 3600 + within("minute", 0, 59)? * 60;
    let shown = clock::days_from_civil(year, month, day) * 86_400 + time;
    // Seconds west of UTC.
    let zone = -within("timeZone", -50_400, 50_400)?;
    Some((zone, shown + within("second", 0, 59)?))
}

/// The device's answer with the time `local` in it, and nothing else changed.
fn with_time(xml: &str, local: i64) -> Result<String, xml_edit::EditError> {
    let t = clock::to_xml(local);
    let values = [
        ("year", i64::from(t.year)),
        ("month", t.month.into()),
        ("day", t.day.into()),
        ("hour", t.hour.into()),
        ("minute", t.minute.into()),
        ("second", t.second.into()),
    ];
    values.iter().try_fold(xml.to_owned(), |xml, (name, v)| {
        xml_edit::set(&xml, &format!("SystemGeneral/{name}"), &v.to_string())
    })
}

/// This computer: the Unix time in ms, and its UTC offset in seconds.
#[derive(Clone, Copy)]
struct Here {
    now_ms: fn() -> i64,
    offset: i64,
}

impl Here {
    fn real() -> Self {
        Self {
            now_ms: || {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as i64)
            },
            offset: clock::computer_offset(),
        }
    }

    fn unix(self) -> i64 {
        (self.now_ms)().div_euclid(1000)
    }
}

/// The device's time section, the zone and time in it, and the Unix time it came at.
async fn section(cam: &BcCamera, here: Here) -> anyhow::Result<(String, i64, i64, i64)> {
    let read = cam.read_device_setting(MSG_ID_GET_GENERAL);
    let xml = tokio::time::timeout(REPLY, read).await??;
    let unix = here.unix();
    let Some((zone, shown)) = parse(&xml) else {
        anyhow::bail!("it doesn't tell its time");
    };
    Ok((xml, zone, shown, unix))
}

/// Read the clock, and the section it is in.
async fn look(cam: &BcCamera, here: Here) -> anyhow::Result<(Clock, String)> {
    let (xml, zone, shown, unix) = section(cam, here).await?;
    let dst = match tokio::time::timeout(REPLY, cam.get_dst()).await? {
        Ok(dst) => Some(dst),
        // It doesn't have that message. Any other failure could hide an hour: no guess then.
        Err(Error::CameraServiceUnavailable { .. } | Error::UnintelligibleReply { .. }) => None,
        Err(e) => return Err(e.into()),
    };
    let clock = Clock::judge(zone, dst.as_ref(), shown, unix, here.offset);
    Ok((clock, xml))
}

/// Set the clock, and check that it was. `agreed`: the user said yes to a big jump. Returns
/// the clock as the device then shows it. `sent` tells whether anything was asked of it.
async fn set(cam: &BcCamera, here: Here, agreed: bool, sent: &mut bool) -> anyhow::Result<Clock> {
    let (mut clock, xml) = look(cam, here).await?;
    if clock.big_jump().is_some() && !agreed {
        anyhow::bail!("its clock has changed since it was read; look at it again");
    }
    // To the nearest second, like reolink_aio.
    let now = ((here.now_ms)() + 500).div_euclid(1000);
    let xml = with_time(&xml, now + clock.offset)?;
    *sent = true;
    cam.write_device_setting(MSG_ID_SET_GENERAL, xml).await?;
    let mut wrong = Err(anyhow::anyhow!("it wasn't checked"));
    for wait in READ_BACK {
        tokio::time::sleep(Duration::from_secs(wait)).await;
        // It may be busy for a moment.
        let (zone, shown, unix) = match section(cam, here).await {
            Ok((_, zone, shown, unix)) => (zone, shown, unix),
            Err(e) => {
                wrong = Err(e.context("it couldn't be checked"));
                continue;
            }
        };
        clock.zone = zone;
        clock.ahead = shown - unix - clock.offset;
        if clock.ahead.abs() <= CLOSE {
            return Ok(clock);
        }
        let now = date_time(clock.shows_at(here.unix()));
        wrong = Err(anyhow::anyhow!("it still shows {now}"));
    }
    wrong
}

/// Where to ask.
#[derive(Clone)]
pub enum Source {
    Device(LiveOpts),
    /// An imaginary device (screenshots and tests): its clock, and whether it can be set.
    Sample(Clock, Result<(), String>),
}

impl Source {
    async fn read(&self) -> anyhow::Result<Clock> {
        let o = match self {
            Source::Device(o) => o,
            Source::Sample(clock, _) => return Ok(*clock),
        };
        let cam = pipeline::connect(o).await?;
        let (mut clock, _) = look(&cam, Here::real()).await?;
        // Without an answer the device decides.
        let info = tokio::time::timeout(REPLY, cam.get_abilityinfo()).await;
        clock.view_only = matches!(info, Ok(Ok(info))
            if crate::restart::view_only(&info, o.channel, "general"));
        Ok(clock)
    }

    async fn set(&self, agreed: bool) -> anyhow::Result<Clock> {
        let o = match self {
            Source::Device(o) => o,
            Source::Sample(clock, answer) => {
                answer.clone().map_err(anyhow::Error::msg)?;
                return Ok(Clock { ahead: 0, ..*clock });
            }
        };
        let cam = pipeline::connect(o).await?;
        let mut sent = false;
        let done = set(&cam, Here::real(), agreed, &mut sent).await;
        // Also after a failure: it may have been set all the same.
        if sent {
            pipeline::clock_was_set(&o.guard, &cam).await;
        }
        done
    }
}

/// What is known about one device's clock.
#[derive(Clone, Debug, Default)]
pub struct Reading {
    pub clock: Option<Clock>,
    /// Being read, or set.
    pub busy: bool,
    /// Why it couldn't be read, or set.
    pub failed: Option<String>,
}

/// The clock of every device on the page, by the device's key prefix. Kept while the page is
/// open.
#[derive(Default)]
pub struct Clocks {
    readings: HashMap<String, Arc<Mutex<Reading>>>,
}

impl Clocks {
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
        let reading = Arc::new(Mutex::new(Reading {
            busy: true,
            ..Default::default()
        }));
        self.readings.insert(prefix.to_owned(), reading.clone());
        let repaint = repaint.clone();
        rt.spawn(async move {
            let got = source.read().await;
            let mut r = reading.lock().unwrap();
            r.busy = false;
            match got {
                Ok(clock) => r.clock = Some(clock),
                Err(e) => {
                    log::debug!("device clock: {e:#}");
                    r.failed = Some(format!("{e:#}"));
                }
            }
            drop(r);
            repaint();
        });
    }

    /// Set the clock of the device `prefix` to this computer's. Nothing is sent while it is
    /// being read or set.
    pub fn set(
        &mut self,
        rt: &tokio::runtime::Handle,
        repaint: &Repaint,
        prefix: &str,
        source: Source,
        agreed: bool,
    ) {
        let reading = self.readings.entry(prefix.to_owned()).or_default().clone();
        {
            let mut r = reading.lock().unwrap();
            if r.busy {
                return;
            }
            r.busy = true;
            r.failed = None;
        }
        let repaint = repaint.clone();
        rt.spawn(async move {
            let (clock, failed) = match source.set(agreed).await {
                Ok(clock) => (Some(clock), None),
                Err(e) => {
                    log::warn!("setting the device's clock: {e:#}");
                    // Show what it has now, not what it had.
                    (source.read().await.ok(), Some(format!("{e:#}")))
                }
            };
            *reading.lock().unwrap() = Reading {
                clock,
                busy: false,
                failed,
            };
            repaint();
        });
    }

    /// Ask the device again, unless it is being asked or set.
    pub fn forget(&mut self, prefix: &str) {
        let busy = |r: &Arc<Mutex<Reading>>| r.lock().unwrap().busy;
        if !self.readings.get(prefix).is_some_and(busy) {
            self.readings.remove(prefix);
        }
    }

    /// The page was left: ask again next time, but don't lose sight of one being set.
    pub fn leave(&mut self) {
        self.readings.retain(|_, r| r.lock().unwrap().busy);
    }

    /// Keep only the devices that `keep` names: one that signs in again is asked again.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.readings.retain(|p, _| keep(p));
    }
}

/// The imaginary devices' clocks: a recorder 12 minutes behind, and a camera in another zone,
/// a little ahead. `NVRLINK_FAKE_CLOCK=refuses` for ones that can't be set.
pub fn sample(recorder: bool) -> Source {
    let here = clock::display_offset();
    let (offset, ahead) = if recorder {
        (here, -754)
    } else {
        (here - 3 * 3600, 20)
    };
    let refuses = std::env::var("NVRLINK_FAKE_CLOCK").is_ok_and(|v| v == "refuses");
    let clock = Clock {
        zone: offset,
        offset,
        ahead,
        view_only: false,
    };
    let answer = if refuses {
        Err("the device refused it".into())
    } else {
        Ok(())
    };
    Source::Sample(clock, answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bc::bc::model::{Bc, BcBody, MSG_ID_GET_DST};
    use bc::bc::xml::BcXml;
    use bc::bc_protocol::connection::mock::{
        MockConnection, MockConnectionBuilder, reply_200_empty, reply_200_xml, reply_err_code,
    };

    const HOUR: i64 = 3600;
    /// 2026-07-01 and 2027-01-15, both 12:00 UTC.
    const JULY: i64 = 1_782_907_200;
    const JANUARY: i64 = 1_800_014_400;

    /// A section with fields the typed structs don't have, as the device writes it.
    fn answer(zone: i64, shown: i64) -> String {
        let t = clock::to_xml(shown);
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<body>\n<SystemGeneral version=\"1.1\">\n\
             <timeZone>{}</timeZone>\n<osdFormat>DMY</osdFormat>\n<timeFormat>1</timeFormat>\n\
             <year>{}</year>\n<month>{}</month>\n<day>{}</day>\n<hour>{}</hour>\n\
             <minute>{}</minute>\n<second>{}</second>\n<language>English</language>\n\
             <deviceName>Yard &amp; gate</deviceName>\n<newThing a='1'> 7 </newThing>\n\
             </SystemGeneral>\n</body>\n",
            -zone, t.year, t.month, t.day, t.hour, t.minute, t.second
        )
    }

    fn schedule(start_month: u8, start_week: u8, end_month: u8, end_week: u8) -> Dst {
        Dst {
            version: "1.1".into(),
            enable: Some(1),
            offset: Some(1),
            start_month: Some(start_month),
            start_week_index: Some(start_week),
            start_weekday: Some("Sunday".into()),
            start_hour: Some(2),
            start_minute: Some(0),
            start_second: Some(0),
            end_month: Some(end_month),
            end_week_index: Some(end_week),
            end_weekday: Some("Sunday".into()),
            end_hour: Some(3),
            end_minute: Some(0),
            end_second: Some(0),
        }
    }
    fn europe() -> Dst {
        schedule(3, 5, 10, 5)
    }
    fn sydney() -> Dst {
        schedule(10, 1, 4, 1)
    }
    fn off() -> Dst {
        Dst {
            enable: Some(0),
            ..europe()
        }
    }

    #[test]
    fn a_clock_is_judged_by_its_own_zone() {
        // Zone, daylight saving, when, what it should be ahead of UTC.
        for (zone, dst, unix, offset) in [
            (1, europe(), JULY, 2),
            (1, europe(), JANUARY, 1),
            (10, sydney(), JULY, 10),
            (10, sydney(), JANUARY, 11),
            (-8, off(), JULY, -8),
            (-8, off(), JANUARY, -8),
        ] {
            // Whatever this computer's zone is.
            for computer in [-5, 0, 1, 2, 11] {
                for ahead in [0, 3, -754, 40_000] {
                    let shown = unix + offset * HOUR + ahead;
                    let c = Clock::judge(zone * HOUR, Some(&dst), shown, unix, computer * HOUR);
                    let got = (c.offset, c.ahead, c.wrong_zone());
                    assert_eq!(got, (offset * HOUR, ahead, None), "{zone} {computer}");
                }
            }
        }
    }

    #[test]
    fn a_clock_set_by_hand_to_the_time_here_is_right() {
        // Its zone was left at the factory's UTC+8. Setting it mustn't move it there.
        let c = Clock::judge(8 * HOUR, Some(&off()), JULY + 2 * HOUR + 9, JULY, 2 * HOUR);
        assert_eq!((c.offset, c.ahead), (2 * HOUR, 9));
        assert_eq!(c.wrong_zone().as_deref(), Some("UTC+8"));
        // Minutes off, or set before daylight saving began or ended here: still the time here.
        for ahead in [-180, 900, HOUR, -HOUR, -HOUR - 60] {
            let shown = JULY + 2 * HOUR + ahead;
            let c = Clock::judge(8 * HOUR, Some(&off()), shown, JULY, 2 * HOUR);
            assert_eq!((c.offset, c.ahead), (2 * HOUR, ahead));
            assert!(c.wrong_zone().is_some());
        }
    }

    #[test]
    fn unknown_daylight_saving_is_no_wrong_hour() {
        let judge = |shown, computer| {
            let c = Clock::judge(HOUR, None, JULY + shown, JULY, computer);
            (c.offset, c.ahead)
        };
        // It shows summer time, or is days off while this computer is on summer time.
        assert_eq!(judge(2 * HOUR, 0), (2 * HOUR, 0));
        assert_eq!(judge(2 * HOUR - 90_000, 2 * HOUR), (2 * HOUR, -90_000));
        // Nothing points to it.
        assert_eq!(judge(HOUR, 0), (HOUR, 0));
        assert_eq!(judge(HOUR + 600, HOUR), (HOUR, 600));
    }

    #[test]
    fn only_the_time_is_changed_in_the_section() {
        let (old, new) = (JULY + HOUR, JANUARY + 59);
        assert_eq!(
            with_time(&answer(HOUR, old), new).unwrap(),
            answer(HOUR, new)
        );
        assert_eq!(parse(&answer(-19_800, old)), Some((-19_800, old)));
        // A device that leaves out a field isn't sent one.
        let short = answer(HOUR, old).replace("<second>0</second>\n", "");
        assert_eq!(parse(&short), None);
        assert!(with_time(&short, new).is_err());
        for (good, bad) in [("month>7<", "month>13<"), ("day>1<", "day>32<")] {
            assert_eq!(parse(&answer(HOUR, old).replace(good, bad)), None);
        }
        // Never set: still a time.
        assert!(parse(&answer(HOUR, 946_684_800)).is_some());
    }

    #[test]
    fn clocks_in_words() {
        assert_eq!(date_time(JULY + 62), "1 Jul 2026, 12:01:02");
        let zones = [0, HOUR, -8 * HOUR, 19_800, -12_600].map(zone_text);
        assert_eq!(zones, ["UTC", "UTC+1", "UTC−8", "UTC+5:30", "UTC−3:30"]);
        let lengths = [20, -60, 754, 3600, 3900, 90_000].map(length);
        assert_eq!(
            lengths,
            [
                "20 s",
                "1 min",
                "12 min 34 s",
                "1 h",
                "1 h 5 min",
                "1 d 1 h"
            ]
        );
        let c = |ahead| Clock {
            zone: 0,
            offset: 0,
            ahead,
            view_only: false,
        };
        assert_eq!(c(5).off_by(), None);
        assert_eq!(c(-20).off_by().as_deref(), Some("20 s behind"));
        assert_eq!(c(60).big_jump(), None);
        let jump = |by| Jump { by, offset: 7200 };
        let back = Jump { by: -61, offset: 0 };
        assert_eq!(c(61).big_jump(), Some(back));
        let text = jump_text(jump(61), 7200);
        assert!(text.contains("1 min 1 s forward") && text.contains("gap"));
        assert!(text.contains("(UTC+2). ") && !text.contains("here"));
        let text = jump_text(jump(-61), 3600);
        assert!(text.contains("back") && text.contains("overlap"));
        assert!(text.contains("(UTC+2), while it is ") && text.contains("(UTC+1) here"));
        // It runs on by itself.
        let c = c(-754);
        assert_eq!(c.shows_at(JULY + 10) - c.shows_at(JULY), 10);
    }

    fn raw(xml: String) -> BcXml {
        BcXml {
            raw: Some(xml),
            ..Default::default()
        }
    }

    fn no_channel(req: &Bc) -> bool {
        matches!(&req.body, BcBody::ModernMsg(m) if m.extension.is_none())
    }

    fn shows(mock: MockConnectionBuilder, xml: String) -> MockConnectionBuilder {
        mock.expect_msg(MSG_ID_GET_GENERAL).reply_with(move |req| {
            assert!(no_channel(req));
            reply_200_xml(req, raw(xml))
        })
    }

    fn saves_daylight(mock: MockConnectionBuilder, dst: Dst) -> MockConnectionBuilder {
        mock.expect_msg(MSG_ID_GET_DST).reply_with(move |req| {
            let dst = Some(dst);
            reply_200_xml(
                req,
                BcXml {
                    dst,
                    ..Default::default()
                },
            )
        })
    }

    fn takes(mock: MockConnectionBuilder, xml: String) -> MockConnectionBuilder {
        mock.expect_msg(MSG_ID_SET_GENERAL)
            .reply_with_xml(move |req, sent| {
                assert!(no_channel(req));
                assert_eq!(sent.raw.as_deref(), Some(xml.as_str()));
                reply_200_empty(req)
            })
    }

    async fn run(
        mock: MockConnectionBuilder,
        here: Here,
        agreed: bool,
    ) -> (anyhow::Result<Clock>, bool) {
        let cam = BcCamera::from_mock_connection(mock.build().await).await;
        let mut sent = false;
        let got = set(&cam, here, agreed, &mut sent).await;
        (got, sent)
    }

    const IN_JULY: fn() -> i64 = || JULY * 1000 + 600;
    const IN_JANUARY: fn() -> i64 = || JANUARY * 1000 + 600;

    #[tokio::test]
    async fn setting_a_clock_keeps_its_zone_and_everything_else() {
        // (Zone, daylight saving, the time here, what it then shows ahead of UTC.)
        for (zone, dst, now_ms, offset) in [
            (1, europe(), IN_JULY, 2),
            (1, europe(), IN_JANUARY, 1),
            (10, sydney(), IN_JULY, 10),
            (10, sydney(), IN_JANUARY, 11),
            (-8, off(), IN_JULY, -8),
        ] {
            for computer in [2, 1, -5] {
                let here = Here {
                    now_ms,
                    offset: computer * HOUR,
                };
                let zone = zone * HOUR;
                // 20 minutes behind; the time is sent to the nearest second.
                let right = here.unix() + 1 + offset * HOUR;
                let mock = shows(MockConnection::new(), answer(zone, right - 1200));
                let mock = takes(saves_daylight(mock, dst.clone()), answer(zone, right));
                let (got, _) = run(shows(mock, answer(zone, right)), here, true).await;
                let c = got.unwrap();
                assert_eq!((c.zone, c.offset, c.ahead), (zone, offset * HOUR, 1));
            }
        }
    }

    const HERE: Here = Here {
        now_ms: IN_JULY,
        offset: 2 * HOUR,
    };
    const RIGHT: i64 = JULY + 2 * HOUR + 1;

    /// Up to and including the message that sets a clock that is `ahead`.
    fn asked_to_set(ahead: i64) -> MockConnectionBuilder {
        let mock = shows(MockConnection::new(), answer(HOUR, RIGHT + ahead));
        takes(saves_daylight(mock, europe()), answer(HOUR, RIGHT))
    }

    #[tokio::test]
    async fn a_clock_that_stays_wrong_is_an_error() {
        let mut mock = asked_to_set(-1200);
        for _ in READ_BACK {
            mock = shows(mock, answer(HOUR, RIGHT - 1200));
        }
        let (got, sent) = run(mock, HERE, true).await;
        assert!(sent);
        let e = got.unwrap_err().to_string();
        assert_eq!(e, "it still shows 1 Jul 2026, 13:40:01");
        // Busy right after: asked again.
        let busy = asked_to_set(-20)
            .expect_msg(MSG_ID_GET_GENERAL)
            .reply_with(|req| reply_err_code(req, 400))
            .expect_msg(MSG_ID_GET_GENERAL)
            .reply_with(|req| reply_err_code(req, 400));
        let (got, _) = run(shows(busy, answer(HOUR, RIGHT)), HERE, false).await;
        assert!(got.is_ok());
        // Six seconds are too many, five are not; a late change counts.
        let mock = shows(asked_to_set(-20), answer(HOUR, RIGHT - 7));
        let (got, _) = run(shows(mock, answer(HOUR, RIGHT - 6)), HERE, false).await;
        assert_eq!(got.unwrap().ahead, -5);
    }

    #[tokio::test]
    async fn a_big_jump_nobody_agreed_to_is_not_made() {
        // The script has no message that sets anything.
        let mock = shows(MockConnection::new(), answer(HOUR, RIGHT - 1200));
        let (got, sent) = run(saves_daylight(mock, europe()), HERE, false).await;
        assert!(got.is_err() && !sent);
    }

    #[tokio::test]
    async fn a_refusal_is_reported() {
        let mock = shows(MockConnection::new(), answer(HOUR, RIGHT - 20));
        let mock = saves_daylight(mock, europe())
            .expect_msg(MSG_ID_SET_GENERAL)
            .reply_with(|req| reply_err_code(req, 400));
        let (got, sent) = run(mock, HERE, false).await;
        assert!(got.is_err() && sent);
    }

    #[tokio::test]
    async fn a_device_without_daylight_saving_settings_can_be_read() {
        let mock = shows(MockConnection::new(), answer(HOUR, RIGHT - 754))
            .expect_msg(MSG_ID_GET_DST)
            .reply_with(|req| reply_err_code(req, 400));
        let cam = BcCamera::from_mock_connection(mock.build().await).await;
        let (c, _) = look(&cam, HERE).await.unwrap();
        // This computer is an hour east of its zone: summer time.
        assert_eq!((c.offset, c.ahead), (2 * HOUR, -753));
    }

    #[tokio::test]
    async fn a_clock_is_read_once_and_set_when_told_to() {
        async fn after(c: &Clocks) -> Reading {
            for _ in 0..400 {
                match c.get("nvr/") {
                    Some(r) if !r.busy => return r,
                    _ => tokio::time::sleep(Duration::from_millis(5)).await,
                }
            }
            panic!("no answer");
        }
        let rt = tokio::runtime::Handle::current();
        let repaint: Repaint = Arc::new(|| {});
        let Source::Sample(clock, _) = sample(true) else {
            unreachable!()
        };
        let mut c = Clocks::default();
        c.read(&rt, &repaint, "nvr/", || Some(sample(true)));
        c.read(&rt, &repaint, "nvr/", || panic!("asked again"));
        assert_eq!(after(&c).await.clock, Some(clock));
        // Refused: the clock it has stays shown, with the reason.
        let refuses = Source::Sample(clock, Err("no".into()));
        c.set(&rt, &repaint, "nvr/", refuses, true);
        let r = after(&c).await;
        assert_eq!((r.clock, r.failed.as_deref()), (Some(clock), Some("no")));
        c.set(&rt, &repaint, "nvr/", Source::Sample(clock, Ok(())), true);
        // Not lost by asking again or leaving the page meanwhile.
        c.forget("nvr/");
        c.leave();
        let r = after(&c).await;
        assert_eq!(r.clock.unwrap().off_by(), None);
        assert_eq!(r.failed, None);
        c.leave();
        assert!(c.get("nvr/").is_none());
    }
}
