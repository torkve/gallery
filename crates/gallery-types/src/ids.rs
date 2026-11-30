//! Integer row identifiers.
//!
//! Every id is a positive `i64` assigned by SQLite (`INTEGER PRIMARY KEY AUTOINCREMENT`,
//! so ids are never reused). On the wire an id is a JSON integer; in a path it is the
//! decimal number. Deserialisation and parsing reject values below 1; `new`/the tuple
//! constructor do not check (database values are trusted).

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

macro_rules! id_type {
    ($($(#[$meta:meta])* $name:ident;)+) => {$(
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
        #[serde(transparent)]
        pub struct $name(pub i64);

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let raw = i64::deserialize(d)?;
                if raw < 1 {
                    return Err(serde::de::Error::custom(concat!(
                        stringify!($name),
                        " must be a positive integer"
                    )));
                }
                Ok(Self(raw))
            }
        }

        impl $name {
            /// Wraps a raw row id.
            pub const fn new(raw: i64) -> Self {
                Self(raw)
            }

            /// The raw row id.
            pub const fn get(self) -> i64 {
                self.0
            }
        }

        impl From<$name> for i64 {
            fn from(id: $name) -> i64 {
                id.0
            }
        }

        impl ::core::fmt::Display for $name {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                ::core::fmt::Display::fmt(&self.0, f)
            }
        }

        impl ::core::str::FromStr for $name {
            type Err = crate::InvalidValue;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s.parse::<i64>() {
                    Ok(raw) if raw >= 1 => Ok(Self(raw)),
                    _ => Err(crate::InvalidValue::new(
                        stringify!($name),
                        format!("{s:?} is not a positive integer"),
                    )),
                }
            }
        }

        impl JsonSchema for $name {
            fn inline_schema() -> bool {
                true
            }

            fn schema_name() -> Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                json_schema!({
                    "type": "integer",
                    "format": "int64",
                    "minimum": 1,
                    "description": concat!(stringify!($name), " (positive row id)"),
                })
            }
        }

        #[cfg(feature = "sqlite")]
        impl rusqlite::types::ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
                Ok(rusqlite::types::ToSqlOutput::from(self.0))
            }
        }

        #[cfg(feature = "sqlite")]
        impl rusqlite::types::FromSql for $name {
            fn column_result(
                value: rusqlite::types::ValueRef<'_>,
            ) -> rusqlite::types::FromSqlResult<Self> {
                value.as_i64().map(Self)
            }
        }
    )+};
}

id_type! {
    /// A row of `media` (one photo or video, possibly with several files).
    MediaId;
    /// A row of `media_files` (a file attached to a media item besides its master).
    MediaFileId;
    /// A row of `roots` (library root, trash directory or companion directory).
    RootId;
    /// A row of `tags`.
    TagId;
    /// A row of `events`.
    EventId;
    /// A row of `persons`.
    PersonId;
    /// A row of `faces`.
    FaceId;
    /// A face cluster label (unnamed group of similar faces).
    FaceClusterId;
    /// A row of `places` (reverse-geocoded locality).
    PlaceId;
    /// A row of `users`.
    UserId;
    /// A row of `sessions` (the secret session token is never exposed).
    SessionId;
    /// A row of `passkeys`.
    PasskeyId;
    /// A row of `devices` (paired phone).
    DeviceId;
    /// A row of `uploads` (resumable upload).
    UploadId;
    /// A row of `saved_searches`.
    SavedSearchId;
    /// A row of `import_rolls`.
    ImportRollId;
    /// A row of `jobs`.
    JobId;
    /// A row of `audit_log`.
    AuditId;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_must_be_positive() {
        assert_eq!(serde_json::from_str::<MediaId>("7").unwrap(), MediaId(7));
        assert!(serde_json::from_str::<MediaId>("0").is_err());
        assert!(serde_json::from_str::<MediaId>("-3").is_err());
        assert_eq!("12".parse::<TagId>().unwrap(), TagId(12));
        assert!("0".parse::<TagId>().is_err());
        assert!("x".parse::<TagId>().is_err());
        assert_eq!(serde_json::to_string(&MediaId(9)).unwrap(), "9");
    }
}
