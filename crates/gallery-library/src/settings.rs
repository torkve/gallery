//! Settings of the library domain (derived from `gallery.toml` by the server) and the
//! capture-time arithmetic that depends on them.

use std::path::PathBuf;

use jiff::tz::TimeZone;
use time::{Duration, UtcOffset};

use gallery_types::api::media::TakenAtInput;
use gallery_types::time::MAX_OFFSET_MIN;
use gallery_types::{LocalDateTime, TakenAt, Timestamp};

use crate::error::{Error, Result};

/// Automatic event rule (DESIGN.md §7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EventMode {
    /// One automatic event per capture day (04:00 boundary).
    #[default]
    Day,
    /// The day rule, additionally split by time gaps and location jumps.
    Smart,
}

/// Parameters of automatic event assignment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EventRules {
    /// Rule.
    pub mode: EventMode,
    /// `Smart`: a capture further than this from every member of a day's event starts
    /// a new event (milliseconds).
    pub smart_gap_ms: i64,
    /// `Smart`: a capture further than this (km) from the nearest-in-time located member
    /// starts a new event.
    pub smart_distance_km: f64,
}

impl Default for EventRules {
    fn default() -> Self {
        Self {
            mode: EventMode::Day,
            smart_gap_ms: 3 * 3_600_000,
            smart_distance_km: 30.0,
        }
    }
}

/// Settings the library needs at run time.
#[derive(Debug, Clone)]
pub struct LibrarySettings {
    /// Zone used for capture times entered without a UTC offset.
    pub default_tz: TimeZone,
    /// Automatic event rule.
    pub events: EventRules,
    /// Server trash directory receiving removed files.
    pub trash_dir: PathBuf,
}

impl LibrarySettings {
    /// Settings with the IANA zone `default_timezone` (e.g. `Europe/Moscow`), resolved
    /// against the system time-zone database.
    pub fn new(default_timezone: &str, events: EventRules, trash_dir: PathBuf) -> Result<Self> {
        let default_tz = TimeZone::get(default_timezone).map_err(|e| {
            Error::invalid(
                "library.default_timezone",
                format!("{default_timezone:?}: {e}"),
            )
        })?;
        Ok(Self {
            default_tz,
            events,
            trash_dir,
        })
    }

    /// Settings with the given trash directory, UTC as default zone and the default
    /// event rule (tests).
    pub fn for_tests(trash_dir: impl Into<PathBuf>) -> Self {
        Self {
            default_tz: TimeZone::UTC,
            events: EventRules::default(),
            trash_dir: trash_dir.into(),
        }
    }
}

/// Resolves a user-entered capture time. With an explicit offset the instant is exact;
/// without one it is derived from `default_tz` and the offset stays unknown (DESIGN.md
/// §4.2 "Times").
pub fn resolve_taken(input: &TakenAtInput, default_tz: &TimeZone) -> Result<TakenAt> {
    let local = input.local;
    match input.offset_min {
        Some(off) => {
            if off.abs() > MAX_OFFSET_MIN {
                return Err(Error::invalid(
                    "taken_at.offset_min",
                    format!("{off} is outside ±{MAX_OFFSET_MIN}"),
                ));
            }
            let offset = UtcOffset::from_whole_seconds(i32::from(off) * 60)
                .map_err(|e| Error::invalid("taken_at.offset_min", e.to_string()))?;
            let utc = Timestamp::from_offset_date_time(local.0.assume_offset(offset));
            Ok(TakenAt {
                utc,
                offset_min: Some(off),
                local,
            })
        }
        None => {
            let dt = local.0;
            let civil = jiff::civil::DateTime::new(
                i16::try_from(dt.year())
                    .map_err(|_| Error::invalid("taken_at.local", "year out of range"))?,
                i8::try_from(u8::from(dt.month()))
                    .map_err(|_| Error::invalid("taken_at.local", "bad month"))?,
                i8::try_from(dt.day()).map_err(|_| Error::invalid("taken_at.local", "bad day"))?,
                i8::try_from(dt.hour())
                    .map_err(|_| Error::invalid("taken_at.local", "bad hour"))?,
                i8::try_from(dt.minute())
                    .map_err(|_| Error::invalid("taken_at.local", "bad minute"))?,
                i8::try_from(dt.second())
                    .map_err(|_| Error::invalid("taken_at.local", "bad second"))?,
                0,
            )
            .map_err(|e| Error::invalid("taken_at.local", e.to_string()))?;
            let ms = civil
                .to_zoned_datetime(default_tz.clone())
                .map_err(|e| Error::invalid("taken_at.local", e.to_string()))?
                .timestamp()
                .as_millisecond();
            Ok(TakenAt {
                utc: Timestamp::from_unix_ms(ms),
                offset_min: None,
                local,
            })
        }
    }
}

/// Shifts a capture time by `seconds` (Shotwell "shift by"): the instant and the wall
/// clock move together, the offset stays.
pub fn shift_taken(t: TakenAt, seconds: i64) -> Result<TakenAt> {
    let err = || Error::invalid("seconds", "shifted time is out of range");
    let ms = seconds.checked_mul(1000).ok_or_else(err)?;
    let utc = t.utc.as_unix_ms().checked_add(ms).ok_or_else(err)?;
    let local = t
        .local
        .0
        .checked_add(Duration::seconds(seconds))
        .ok_or_else(err)?;
    if !(1..=9999).contains(&local.year()) {
        return Err(err());
    }
    Ok(TakenAt {
        utc: Timestamp::from_unix_ms(utc),
        offset_min: t.offset_min,
        local: LocalDateTime(local),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(local: &str, offset_min: Option<i16>) -> TakenAtInput {
        TakenAtInput {
            local: local.parse().unwrap(),
            offset_min,
        }
    }

    #[test]
    fn explicit_offset_is_exact() {
        let t = resolve_taken(&input("2024-05-17T12:30:00", Some(180)), &TimeZone::UTC).unwrap();
        assert_eq!(t.utc, "2024-05-17T09:30:00Z".parse().unwrap());
        assert_eq!(t.offset_min, Some(180));
        assert!(resolve_taken(&input("2024-05-17T12:30:00", Some(2000)), &TimeZone::UTC).is_err());
    }

    #[test]
    fn default_zone_is_used_without_offset() {
        let tz = TimeZone::get("Europe/Moscow").unwrap();
        let t = resolve_taken(&input("2024-05-17T12:30:00", None), &tz).unwrap();
        assert_eq!(t.utc, "2024-05-17T09:30:00Z".parse().unwrap());
        assert_eq!(t.offset_min, None);
    }

    #[test]
    fn shift_moves_both_clocks() {
        let t = resolve_taken(&input("2024-05-17T23:30:00", Some(0)), &TimeZone::UTC).unwrap();
        let s = shift_taken(t, 3600).unwrap();
        assert_eq!(s.local.to_string(), "2024-05-18T00:30:00");
        assert_eq!(s.utc.as_unix_ms() - t.utc.as_unix_ms(), 3_600_000);
        assert!(shift_taken(t, i64::MAX).is_err());
    }
}
