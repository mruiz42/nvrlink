//! Wall-clock arithmetic for playback.
//!
//! Devices talk in their own local calendar times (`XmlTime`), while media frames carry
//! Unix timestamps. Inside the app, times are "local seconds": seconds since 1970-01-01
//! 00:00 in the *display* time zone (the computer's), shared by every device, so cameras
//! of different devices line up on one timeline. A device's own local time is the display
//! time plus its `shift` (its UTC offset minus the display offset; 0 when both agree).

use std::sync::atomic::{AtomicI64, Ordering};

use bc::bc::xml::XmlTime;

/// The display UTC offset in seconds (`i64::MIN` until known).
static DISPLAY: AtomicI64 = AtomicI64::new(i64::MIN);

/// Read the computer's UTC offset. Call at the very start of `main`: on Unix the time zone
/// can only be read safely while the process has a single thread.
pub fn init_display_offset() {
    if let Ok(o) = time::UtcOffset::current_local_offset() {
        DISPLAY.store(i64::from(o.whole_seconds()), Ordering::Relaxed);
    }
}

/// When the computer's zone couldn't be read, the first device's zone is used.
pub fn adopt_display_offset(device: i64) {
    let _ = DISPLAY.compare_exchange(i64::MIN, device, Ordering::Relaxed, Ordering::Relaxed);
}

/// The display UTC offset in seconds (UTC until known).
pub fn display_offset() -> i64 {
    match DISPLAY.load(Ordering::Relaxed) {
        i64::MIN => 0,
        o => o,
    }
}

/// This computer's UTC offset in seconds right now. Unlike the display offset it changes with
/// daylight saving while the app runs: for what has to be right now, like a device's clock.
pub fn computer_offset() -> i64 {
    offset_now().unwrap_or_else(display_offset)
}

#[cfg(unix)]
fn offset_now() -> Option<i64> {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let now = libc::time_t::try_from(now).ok()?;
    let mut local = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: both pointers are valid for the call, and all zeros is a valid `tm`. It reads
    // `TZ`, which nothing in this app changes: that is what makes it unsafe with threads.
    let local = unsafe {
        (!libc::localtime_r(&now, local.as_mut_ptr()).is_null()).then(|| local.assume_init())
    }?;
    Some(local.tm_gmtoff)
}

#[cfg(not(unix))]
fn offset_now() -> Option<i64> {
    let offset = time::UtcOffset::current_local_offset().ok()?;
    Some(i64::from(offset.whole_seconds()))
}

/// Display local seconds right now.
pub fn now_display() -> i64 {
    now_local(display_offset())
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i32, m: u8, d: u8) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of [`days_from_civil`].
pub fn civil_from_days(z: i64) -> (i32, u8, u8) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let y = (yoe + era * 400 + i64::from(m <= 2)) as i32;
    (y, m, d)
}

pub fn days_in_month(y: i32, m: u8) -> u8 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// A calendar day.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Day {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

impl Day {
    pub fn from_local(secs: i64) -> Self {
        let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
        Self { year, month, day }
    }
    /// Local seconds at 00:00:00 of this day.
    pub fn start(self) -> i64 {
        days_from_civil(self.year, self.month, self.day) * 86_400
    }
    pub fn add_days(self, n: i64) -> Self {
        Self::from_local(self.start() + n * 86_400)
    }
    pub fn add_months(self, n: i32) -> Self {
        let total = self.year * 12 + i32::from(self.month) - 1 + n;
        let (year, month) = (total.div_euclid(12), (total.rem_euclid(12) + 1) as u8);
        Self {
            year,
            month,
            day: self.day.min(days_in_month(year, month)),
        }
    }
    pub fn first_of_month(self) -> Self {
        Self { day: 1, ..self }
    }
    /// 0 = Monday … 6 = Sunday
    pub fn weekday(self) -> u8 {
        // 1970-01-01 was a Thursday (3).
        ((days_from_civil(self.year, self.month, self.day) + 3).rem_euclid(7)) as u8
    }
}

pub fn to_xml(secs: i64) -> XmlTime {
    let d = Day::from_local(secs);
    let s = secs.rem_euclid(86_400);
    XmlTime {
        year: d.year,
        month: d.month,
        day: d.day,
        hour: (s / 3600) as u8,
        minute: (s / 60 % 60) as u8,
        second: (s % 60) as u8,
    }
}

pub fn from_xml(t: &XmlTime) -> i64 {
    days_from_civil(t.year, t.month, t.day) * 86_400
        + i64::from(t.hour) * 3600
        + i64::from(t.minute) * 60
        + i64::from(t.second)
}

/// "HH:MM:SS" of a local time.
pub fn hms(secs: i64) -> String {
    let s = secs.rem_euclid(86_400);
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// Local seconds right now, given the device's UTC offset.
pub fn now_local(offset: i64) -> i64 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    unix + offset
}

/// Places the frames of one recording in time, in the device's local time.
///
/// Key frames carry Unix seconds, so a frame's local time is that plus the device's UTC
/// offset. Not every camera keeps to it: some stamp their frames in local time, which put
/// them hours away from the recording they are in (the 15:08 clip showed as 7:08 at
/// UTC-8), and footage from the other side of a daylight-saving change is an hour off
/// today's offset. So the first key frame is checked against its recording, which the
/// device lists in its own time, and the rest of the recording follows that.
pub struct FrameClock {
    /// The device's UTC offset in seconds.
    offset: i64,
    /// Start and end of the recording, device-local seconds.
    recording: (i64, i64),
    /// Where in it the device was asked to start.
    asked: i64,
    /// (Unix seconds, µs counter) of the last key frame, to place the frames after it.
    base: Option<(i64, u32)>,
    /// Seconds to add to what the key frames say; chosen at the first one.
    correction: Option<i64>,
}

impl FrameClock {
    pub fn new(offset: i64, recording: (i64, i64), asked: i64) -> Self {
        Self {
            offset,
            recording,
            asked,
            base: None,
            correction: None,
        }
    }

    /// A key frame stamped `unix`, at `us` on the camera's counter. Returns the correction
    /// when this frame showed that one is needed (once per recording, for the log).
    pub fn key_frame(&mut self, unix: i64, us: u32) -> Option<i64> {
        self.base = Some((unix, us));
        if self.correction.is_some() {
            return None;
        }
        let c = correction(unix + self.offset, self.recording, self.asked);
        self.correction = Some(c);
        (c != 0).then_some(c)
    }

    /// Device-local milliseconds of the frame at `us`; `None` before the first key frame.
    pub fn position_ms(&self, us: u32) -> Option<i64> {
        let (unix, us0) = self.base?;
        let local = unix + self.offset + self.correction.unwrap_or(0);
        Some(local * 1000 + i64::from(us.wrapping_sub(us0) / 1_000))
    }
}

/// What to add to a first key frame's local time `shown` so that it falls in its
/// `recording`, where playback was `asked` to start: nothing if it does already, whole
/// quarter hours if that brings it in (a time zone), else whatever puts it at `asked` (a
/// clock that is simply wrong).
fn correction(shown: i64, (start, end): (i64, i64), asked: i64) -> i64 {
    // The key frame before the start can be a few seconds earlier.
    const LEAD: i64 = 30;
    const QUARTER: i64 = 900;
    let inside = |t: i64| (start - LEAD..=end).contains(&t);
    if inside(shown) {
        return 0;
    }
    let off = asked - shown;
    let zone = (off + QUARTER / 2).div_euclid(QUARTER) * QUARTER;
    if inside(shown + zone) { zone } else { off }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PST: i64 = -8 * 3600;
    /// 15:08:00 to 15:08:24 on some day, device-local.
    const CLIP: (i64, i64) = (
        20_000 * 86_400 + 15 * 3600 + 480,
        20_000 * 86_400 + 15 * 3600 + 504,
    );

    /// Where a clip's first frame, stamped `unix`, and one 1.5 s later are placed.
    fn placed(unix: i64, offset: i64, recording: (i64, i64), asked: i64) -> (String, i64) {
        let mut c = FrameClock::new(offset, recording, asked);
        assert_eq!(c.position_ms(0), None, "nothing before a key frame");
        // The counter wraps between the two.
        c.key_frame(unix, u32::MAX - 500_000);
        let (a, b) = (
            c.position_ms(u32::MAX - 500_000).unwrap(),
            c.position_ms(999_999).unwrap(),
        );
        (hms(a.div_euclid(1000)), b - a)
    }

    #[test]
    fn frames_stamped_in_utc_are_placed_as_they_say() {
        let unix = CLIP.0 - PST;
        assert_eq!(placed(unix, PST, CLIP, CLIP.0), ("15:08:00".into(), 1_500));
        // The key frame just before the start stays where it is.
        assert_eq!(placed(unix - 3, PST, CLIP, CLIP.0).0, "15:07:57");
    }

    #[test]
    fn frames_stamped_in_local_time_show_the_recordings_time() {
        // Was 07:08:01: the offset counted twice.
        assert_eq!(placed(CLIP.0 + 1, PST, CLIP, CLIP.0).0, "15:08:01");
        // East of Greenwich it was hours late, past the recording's end.
        assert_eq!(placed(CLIP.0 + 1, 19_800, CLIP, CLIP.0).0, "15:08:01");
    }

    #[test]
    fn footage_from_before_a_daylight_saving_change_keeps_its_time() {
        // Recorded at UTC-7, played at UTC-8.
        let unix = CLIP.0 + 7 * 3600 + 2;
        assert_eq!(placed(unix, PST, CLIP, CLIP.0).0, "15:08:02");
    }

    #[test]
    fn a_wrong_camera_clock_counts_from_where_playback_was_asked_to_start() {
        for drift in [-400, 437, 9 * 86_400 + 1_234] {
            let asked = CLIP.0 + 5;
            assert_eq!(placed(CLIP.0 - PST + drift, PST, CLIP, asked).0, "15:08:05");
        }
    }

    #[test]
    fn a_device_that_starts_elsewhere_in_the_recording_is_believed() {
        // Asked for half past, it starts at the top of the hour.
        let hour = (CLIP.0 - 480, CLIP.0 - 480 + 3_600);
        assert_eq!(
            placed(hour.0 - PST, PST, hour, hour.0 + 1_800).0,
            "15:00:00"
        );
    }

    #[test]
    fn a_correction_is_chosen_once_per_recording() {
        let mut c = FrameClock::new(PST, CLIP, CLIP.0);
        assert_eq!(c.key_frame(CLIP.0, 0), Some(8 * 3600));
        assert_eq!(c.key_frame(CLIP.0 + 2, 2_000_000), None);
        assert_eq!(c.position_ms(2_500_000), Some(CLIP.0 * 1000 + 2_500));
    }

    #[test]
    fn civil_round_trip() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        for z in [-1000, 0, 11_017, 20_000, 20_787] {
            let (y, m, d) = civil_from_days(z);
            assert_eq!(days_from_civil(y, m, d), z);
        }
    }

    #[test]
    fn xml_round_trip() {
        let t = XmlTime {
            year: 2026,
            month: 11,
            day: 30,
            hour: 0,
            minute: 37,
            second: 49,
        };
        assert_eq!(to_xml(from_xml(&t)), t);
        assert_eq!(hms(from_xml(&t)), "00:37:49");
    }

    #[test]
    fn day_maths() {
        let d = Day {
            year: 2026,
            month: 11,
            day: 30,
        };
        assert_eq!(
            d.add_days(1),
            Day {
                year: 2026,
                month: 12,
                day: 1
            }
        );
        assert_eq!(
            d.add_months(3),
            Day {
                year: 2027,
                month: 2,
                day: 28
            }
        );
        assert_eq!(d.weekday(), 0); // 2026-11-30 is a Monday
        assert_eq!(days_in_month(2028, 2), 29);
    }
}
