//! Content digests.
//!
//! SHA-256 is the content hash used for uploads, dedupe and `ignored_hashes`; MD5 is
//! kept only to match Shotwell rows (DESIGN.md §4.2). Wire: lowercase hex. Database:
//! `BLOB` of 32 / 16 bytes.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::InvalidValue;

fn write_hex(f: &mut fmt::Formatter<'_>, bytes: &[u8]) -> fmt::Result {
    for b in bytes {
        write!(f, "{b:02x}")?;
    }
    Ok(())
}

fn parse_hex<const N: usize>(type_name: &'static str, s: &str) -> Result<[u8; N], InvalidValue> {
    let err = || InvalidValue::new(type_name, format!("expected {} hex digits", N * 2));
    if s.len() != N * 2 || !s.is_ascii() {
        return Err(err());
    }
    let mut out = [0u8; N];
    for (i, [h, l]) in s.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let hi = (*h as char).to_digit(16).ok_or_else(err)?;
        let lo = (*l as char).to_digit(16).ok_or_else(err)?;
        out[i] = (hi * 16 + lo) as u8;
    }
    Ok(out)
}

macro_rules! digest_type {
    ($(#[$meta:meta])* $name:ident, $len:literal, $hexlen:literal, $desc:literal) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub [u8; $len]);

        impl $name {
            /// Digest length in bytes.
            pub const LEN: usize = $len;

            /// From a byte slice of exactly [`Self::LEN`] bytes.
            pub fn from_slice(b: &[u8]) -> Result<Self, InvalidValue> {
                <[u8; $len]>::try_from(b)
                    .map(Self)
                    .map_err(|_| InvalidValue::new(stringify!($name), format!("expected {} bytes", $len)))
            }

            /// The raw bytes.
            pub fn as_bytes(&self) -> &[u8; $len] {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write_hex(f, &self.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "("))?;
                write_hex(f, &self.0)?;
                f.write_str(")")
            }
        }

        impl FromStr for $name {
            type Err = InvalidValue;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                parse_hex::<$len>(stringify!($name), s).map(Self)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = Cow::<str>::deserialize(d)?;
                s.parse().map_err(serde::de::Error::custom)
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
                    "type": "string",
                    "pattern": concat!("^[0-9a-f]{", $hexlen, "}$"),
                    "description": $desc,
                })
            }
        }

        #[cfg(feature = "sqlite")]
        impl rusqlite::types::ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
                Ok(rusqlite::types::ToSqlOutput::from(&self.0[..]))
            }
        }

        #[cfg(feature = "sqlite")]
        impl rusqlite::types::FromSql for $name {
            fn column_result(
                value: rusqlite::types::ValueRef<'_>,
            ) -> rusqlite::types::FromSqlResult<Self> {
                Self::from_slice(value.as_blob()?)
                    .map_err(|e| rusqlite::types::FromSqlError::Other(Box::new(e)))
            }
        }
    };
}

digest_type!(
    /// SHA-256 digest of a file's full content.
    Sha256Digest,
    32,
    64,
    "SHA-256, 64 lowercase hex digits"
);
digest_type!(
    /// MD5 digest of a file's full content (legacy, Shotwell matching only).
    Md5Digest,
    16,
    32,
    "MD5, 32 lowercase hex digits"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trip() {
        let hex = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let d: Sha256Digest = hex.parse().unwrap();
        assert_eq!(d.to_string(), hex);
        let json = serde_json::to_string(&d).unwrap();
        assert_eq!(json, format!("\"{hex}\""));
        assert_eq!(serde_json::from_str::<Sha256Digest>(&json).unwrap(), d);
        assert!("abc".parse::<Sha256Digest>().is_err());
        assert!(hex.replace('e', "g").parse::<Sha256Digest>().is_err());
        assert!(
            "d41d8cd98f00b204e9800998ecf8427e"
                .parse::<Md5Digest>()
                .is_ok()
        );
        // Uppercase input is accepted; output is always lowercase.
        let upper: Sha256Digest = hex.to_uppercase().parse().unwrap();
        assert_eq!(upper, d);
    }
}
