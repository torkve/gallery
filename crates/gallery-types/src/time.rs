//! Time values.
//!
//! * [`Timestamp`]: a UTC instant with millisecond precision. Wire: RFC 3339 string
//!   (`2024-05-17T09:30:00Z`, fractional seconds when non-zero). Database: `INTEGER`
//!   unix milliseconds.
//! * [`LocalDateTime`]: a naive wall-clock time without zone, `YYYY-MM-DDTHH:MM:SS`.
//!   Database: the same `TEXT`.
//! * [`LocalDate`]: a calendar date, `YYYY-MM-DD`.
//! * [`TakenAt`]: capture time as stored in `media` (`taken_utc`, `taken_offset_min`,
//!   `taken_local`, DESIGN.md §4.2).
//!
//! Library code never reads the clock: `now` is passed in as a [`Timestamp`].

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use time::format_description::FormatItem;
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::{Date, OffsetDateTime, PrimitiveDateTime};

use crate::InvalidValue;

const LOCAL_DATE_TIME: &[FormatItem<'static>] =
    format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]");
const LOCAL_DATE: &[FormatItem<'static>] = format_description!("[year]-[month]-[day]");

/// A UTC instant, millisecond precision (unix epoch milliseconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(i64);

impl Timestamp {
    /// From unix epoch milliseconds.
    pub const fn from_unix_ms(ms: i64) -> Self {
        Self(ms)
    }

    /// From unix epoch seconds.
    pub const fn from_unix_secs(secs: i64) -> Self {
        Self(secs.saturating_mul(1000))
    }

    /// Unix epoch milliseconds.
    pub const fn as_unix_ms(self) -> i64 {
        self.0
    }

    /// Unix epoch seconds (floor).
    pub const fn as_unix_secs(self) -> i64 {
        self.0.div_euclid(1000)
    }

    /// The current time from the system clock. Only the outermost layer (server
    /// clock, CLI) calls this; everything else receives `now` as a parameter.
    pub fn now() -> Self {
        let ms = OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
        Self(i64::try_from(ms).unwrap_or(i64::MAX))
    }

    /// `self + d`, saturating.
    pub fn saturating_add(self, d: std::time::Duration) -> Self {
        let ms = i64::try_from(d.as_millis()).unwrap_or(i64::MAX);
        Self(self.0.saturating_add(ms))
    }

    /// `self - d`, saturating.
    pub fn saturating_sub(self, d: std::time::Duration) -> Self {
        let ms = i64::try_from(d.as_millis()).unwrap_or(i64::MAX);
        Self(self.0.saturating_sub(ms))
    }

    /// Converts to a `time::OffsetDateTime` in UTC.
    pub fn to_offset_date_time(self) -> Result<OffsetDateTime, InvalidValue> {
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(self.0) * 1_000_000)
            .map_err(|e| InvalidValue::new("Timestamp", e.to_string()))
    }

    /// Converts from a `time::OffsetDateTime` (any offset), truncating to milliseconds.
    pub fn from_offset_date_time(t: OffsetDateTime) -> Self {
        let ms = t.unix_timestamp_nanos().div_euclid(1_000_000);
        Self(i64::try_from(ms).unwrap_or(if ms < 0 { i64::MIN } else { i64::MAX }))
    }

    /// RFC 3339 in UTC (`Z`); fails for instants outside years 1…9999.
    pub fn try_to_rfc3339(self) -> Result<String, InvalidValue> {
        let t = self.to_offset_date_time()?;
        if !(1..=9999).contains(&t.year()) {
            return Err(InvalidValue::new(
                "Timestamp",
                format!("{} ms is outside years 1..=9999", self.0),
            ));
        }
        t.format(&Rfc3339)
            .map_err(|e| InvalidValue::new("Timestamp", e.to_string()))
    }

    /// RFC 3339 in UTC (`Z`); out-of-range instants render as `<ms>ms` (diagnostics
    /// only — serialisation rejects them).
    pub fn to_rfc3339(self) -> String {
        self.try_to_rfc3339()
            .unwrap_or_else(|_| format!("{}ms", self.0))
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_rfc3339())
    }
}

impl FromStr for Timestamp {
    type Err = InvalidValue;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        OffsetDateTime::parse(s, &Rfc3339)
            .map(Self::from_offset_date_time)
            .map_err(|e| InvalidValue::new("Timestamp", format!("{s:?}: {e}")))
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let text = self.try_to_rfc3339().map_err(serde::ser::Error::custom)?;
        s.serialize_str(&text)
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = Cow::<str>::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for Timestamp {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "Timestamp".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "format": "date-time",
            "description": "UTC instant, RFC 3339 (millisecond precision)",
        })
    }
}

/// A wall-clock date and time without zone (`YYYY-MM-DDTHH:MM:SS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalDateTime(pub PrimitiveDateTime);

impl LocalDateTime {
    /// The date part.
    pub fn date(self) -> LocalDate {
        LocalDate(self.0.date())
    }
}

impl fmt::Display for LocalDateTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.format(LOCAL_DATE_TIME) {
            Ok(s) => f.write_str(&s),
            Err(_) => Err(fmt::Error),
        }
    }
}

impl FromStr for LocalDateTime {
    type Err = InvalidValue;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        PrimitiveDateTime::parse(s, LOCAL_DATE_TIME)
            .map(Self)
            .map_err(|e| InvalidValue::new("LocalDateTime", format!("{s:?}: {e}")))
    }
}

impl Serialize for LocalDateTime {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for LocalDateTime {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = Cow::<str>::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for LocalDateTime {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "LocalDateTime".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^\\d{4}-\\d{2}-\\d{2}T\\d{2}:\\d{2}:\\d{2}$",
            "description": "Wall-clock time without zone, YYYY-MM-DDTHH:MM:SS",
        })
    }
}

/// A calendar date (`YYYY-MM-DD`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalDate(pub Date);

impl fmt::Display for LocalDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.format(LOCAL_DATE) {
            Ok(s) => f.write_str(&s),
            Err(_) => Err(fmt::Error),
        }
    }
}

impl FromStr for LocalDate {
    type Err = InvalidValue;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Date::parse(s, LOCAL_DATE)
            .map(Self)
            .map_err(|e| InvalidValue::new("LocalDate", format!("{s:?}: {e}")))
    }
}

impl Serialize for LocalDate {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for LocalDate {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = Cow::<str>::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for LocalDate {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "LocalDate".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "format": "date",
            "description": "Calendar date, YYYY-MM-DD",
        })
    }
}

/// Capture time of a media item (DESIGN.md §4.2 "Times").
///
/// `utc` is the instant. `offset_min` is the photographer's UTC offset in minutes when
/// known (`None` means unknown, which is distinct from `Some(0)` = UTC); when it is
/// unknown, `utc` was derived from `local` with the library's configured default zone.
/// `local` is the naive wall-clock time shown to users.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TakenAt {
    /// The capture instant.
    pub utc: Timestamp,
    /// UTC offset in minutes (−1080…1080) when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_min: Option<i16>,
    /// Wall-clock capture time for display.
    pub local: LocalDateTime,
}

/// Largest allowed UTC offset magnitude in minutes (±18 h).
pub const MAX_OFFSET_MIN: i16 = 18 * 60;

#[cfg(feature = "sqlite")]
mod sql {
    use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};

    use super::{LocalDate, LocalDateTime, Timestamp};

    impl ToSql for Timestamp {
        fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
            Ok(ToSqlOutput::from(self.0))
        }
    }

    impl FromSql for Timestamp {
        fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
            value.as_i64().map(Self)
        }
    }

    impl ToSql for LocalDateTime {
        fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
            Ok(ToSqlOutput::from(self.to_string()))
        }
    }

    impl FromSql for LocalDateTime {
        fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
            value
                .as_str()?
                .parse()
                .map_err(|e| FromSqlError::Other(Box::new(e)))
        }
    }

    impl ToSql for LocalDate {
        fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
            Ok(ToSqlOutput::from(self.to_string()))
        }
    }

    impl FromSql for LocalDate {
        fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
            value
                .as_str()?
                .parse()
                .map_err(|e| FromSqlError::Other(Box::new(e)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_round_trip() {
        let t = Timestamp::from_unix_ms(1_715_938_200_123);
        let json = serde_json::to_string(&t).unwrap();
        assert_eq!(json, "\"2024-05-17T09:30:00.123Z\"");
        assert_eq!(serde_json::from_str::<Timestamp>(&json).unwrap(), t);
        let whole = Timestamp::from_unix_secs(1_715_938_200);
        assert_eq!(whole.to_rfc3339(), "2024-05-17T09:30:00Z");
        // Offsets are accepted on input and normalised to UTC.
        let with_offset: Timestamp = "2024-05-17T12:30:00+03:00".parse().unwrap();
        assert_eq!(with_offset, whole);
        assert!("2024-05-17".parse::<Timestamp>().is_err());
        assert!(serde_json::to_string(&Timestamp::from_unix_ms(i64::MAX)).is_err());
        assert!(serde_json::to_string(&Timestamp::from_unix_ms(i64::MIN)).is_err());
    }

    #[test]
    fn local_values_round_trip() {
        let l: LocalDateTime = "2024-05-17T12:30:05".parse().unwrap();
        assert_eq!(
            serde_json::to_string(&l).unwrap(),
            "\"2024-05-17T12:30:05\""
        );
        assert_eq!(l.date().to_string(), "2024-05-17");
        assert!("2024-05-17 12:30:05".parse::<LocalDateTime>().is_err());
        let d: LocalDate = serde_json::from_str("\"2023-12-31\"").unwrap();
        assert_eq!(d.to_string(), "2023-12-31");
    }

    #[test]
    fn taken_at_unknown_offset_is_omitted() {
        let t = TakenAt {
            utc: Timestamp::from_unix_secs(1_715_938_200),
            offset_min: None,
            local: "2024-05-17T12:30:00".parse().unwrap(),
        };
        let v = serde_json::to_value(t).unwrap();
        assert!(v.get("offset_min").is_none());
        assert_eq!(serde_json::from_value::<TakenAt>(v).unwrap(), t);
    }
}
