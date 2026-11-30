//! Shotwell times → gallery times, through the configured `shotwell_timezone`.
//!
//! Shotwell turns EXIF `DateTimeOriginal` into `exposure_time` with
//! `mktime(isdst = -1)` in the zone of the machine it ran on, and shows it with
//! `localtime` (`MediaMetadata.vala`). The stored `time_t` is therefore an instant; the
//! wall clock Shotwell displays is that instant in the library's zone, which is what
//! `taken_local` receives. Each instant has exactly one wall clock, so the conversion is
//! deterministic across DST changes:
//!
//! * a wall time inside a spring-forward gap was already moved by Shotwell's `mktime`
//!   (glibc moves it forward by the gap); the import shows the moved time, as Shotwell
//!   does;
//! * the two instants of a repeated autumn hour both show that hour, with their
//!   different offsets reflected in `taken_utc`.
//!
//! The camera's real UTC offset is not known, so `taken_offset_min` stays NULL (the same
//! as a capture time entered without an offset).

use jiff::Timestamp as JiffTimestamp;
use jiff::tz::TimeZone;

use gallery_types::LocalDate;
use shotwell_import::ShotwellTime;

/// Converts Shotwell times in one IANA zone.
#[derive(Debug, Clone)]
pub(crate) struct Clock {
    tz: TimeZone,
    name: String,
}

/// A converted capture time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Taken {
    /// Instant, unix milliseconds.
    pub utc_ms: i64,
    /// Wall clock in the library zone, `YYYY-MM-DDTHH:MM:SS`.
    pub local: String,
}

impl Clock {
    /// The zone `name` (e.g. `Europe/Moscow`) from the system time-zone database.
    pub fn new(name: &str) -> Result<Self, String> {
        let tz = TimeZone::get(name).map_err(|e| format!("unknown time zone {name:?}: {e}"))?;
        Ok(Self {
            tz,
            name: name.to_owned(),
        })
    }

    /// The zone name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// A Unix time in seconds as unix milliseconds; `None` when out of range.
    pub fn instant_ms(t: ShotwellTime) -> Option<i64> {
        JiffTimestamp::from_second(t.0).ok()?;
        t.0.checked_mul(1000)
    }

    /// `exposure_time` → instant + wall clock; `None` when the value is outside the
    /// years 1…9999.
    pub fn taken(&self, t: ShotwellTime) -> Option<Taken> {
        let ts = JiffTimestamp::from_second(t.0).ok()?;
        let dt = ts.to_zoned_datetime(self.tz.clone()).datetime();
        if !(1..=9999).contains(&dt.year()) {
            return None;
        }
        Some(Taken {
            utc_ms: t.0.checked_mul(1000)?,
            local: format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
                dt.year(),
                dt.month(),
                dt.day(),
                dt.hour(),
                dt.minute(),
                dt.second()
            ),
        })
    }

    /// The local calendar date of a Unix time and whether it is exactly local
    /// midnight (Shotwell's saved-search dates are local midnights).
    pub fn local_date(&self, t: ShotwellTime) -> Option<(LocalDate, bool)> {
        let ts = JiffTimestamp::from_second(t.0).ok()?;
        let dt = ts.to_zoned_datetime(self.tz.clone()).datetime();
        let month = time::Month::try_from(u8::try_from(dt.month()).ok()?).ok()?;
        let date = time::Date::from_calendar_date(
            i32::from(dt.year()),
            month,
            u8::try_from(dt.day()).ok()?,
        )
        .ok()?;
        let midnight = dt.hour() == 0 && dt.minute() == 0 && dt.second() == 0;
        Some((LocalDate(date), midnight))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(rfc3339: &str) -> ShotwellTime {
        let ts: JiffTimestamp = rfc3339.parse().unwrap();
        ShotwellTime(ts.as_second())
    }

    #[test]
    fn unknown_zone_fails() {
        assert!(Clock::new("Mars/Olympus").is_err());
    }

    #[test]
    fn plain_conversion() {
        let c = Clock::new("Europe/Moscow").unwrap();
        // 2019-07-14 07:40:00 UTC = 10:40 MSK (+3).
        let t = c.taken(ShotwellTime(1_563_090_000)).unwrap();
        assert_eq!(t.utc_ms, 1_563_090_000_000);
        assert_eq!(t.local, "2019-07-14T10:40:00");
        // Moscow kept +4 all year in 2011–2014.
        let t = c.taken(secs("2012-01-15T08:00:00Z")).unwrap();
        assert_eq!(t.local, "2012-01-15T12:00:00");
    }

    #[test]
    fn dst_overlap_keeps_both_instants() {
        let c = Clock::new("Europe/Berlin").unwrap();
        // 2021-10-31: 02:00–03:00 local happens twice (CEST +2, then CET +1).
        let first = c.taken(secs("2021-10-31T00:30:00Z")).unwrap();
        let second = c.taken(secs("2021-10-31T01:30:00Z")).unwrap();
        assert_eq!(first.local, "2021-10-31T02:30:00");
        assert_eq!(second.local, "2021-10-31T02:30:00");
        assert_eq!(second.utc_ms - first.utc_ms, 3_600_000);
    }

    #[test]
    fn dst_gap_shows_the_moved_time() {
        let c = Clock::new("Europe/Berlin").unwrap();
        // 2021-03-28 02:30 does not exist; mktime(isdst=-1) yields 03:30 CEST =
        // 01:30 UTC, which is what Shotwell stored and displays.
        let t = c.taken(secs("2021-03-28T01:30:00Z")).unwrap();
        assert_eq!(t.local, "2021-03-28T03:30:00");
        // The last second before the gap.
        let t = c.taken(secs("2021-03-28T00:59:59Z")).unwrap();
        assert_eq!(t.local, "2021-03-28T01:59:59");
        let t = c.taken(secs("2021-03-28T01:00:00Z")).unwrap();
        assert_eq!(t.local, "2021-03-28T03:00:00");
    }

    #[test]
    fn southern_hemisphere_and_out_of_range() {
        let c = Clock::new("Australia/Sydney").unwrap();
        // 2021-04-04 03:00 AEDT → 02:00 AEST: 02:30 local twice.
        assert_eq!(
            c.taken(secs("2021-04-03T15:30:00Z")).unwrap().local,
            "2021-04-04T02:30:00"
        );
        assert_eq!(
            c.taken(secs("2021-04-03T16:30:00Z")).unwrap().local,
            "2021-04-04T02:30:00"
        );
        assert_eq!(c.taken(ShotwellTime(i64::MAX)), None);
        assert_eq!(c.taken(ShotwellTime(-70_000_000_000)), None);
        assert_eq!(Clock::instant_ms(ShotwellTime(i64::MAX)), None);
    }

    #[test]
    fn local_dates() {
        let c = Clock::new("Europe/Moscow").unwrap();
        // 2019-07-14 00:00 MSK.
        let (d, midnight) = c.local_date(ShotwellTime(1_563_051_600)).unwrap();
        assert_eq!(d.to_string(), "2019-07-14");
        assert!(midnight);
        let (d, midnight) = c.local_date(ShotwellTime(1_563_062_400)).unwrap();
        assert_eq!(d.to_string(), "2019-07-14");
        assert!(!midnight);
    }
}
