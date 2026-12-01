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

#[cfg(test)]
mod tests {
    use super::*;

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
