//! Row identifiers and Shotwell's textual media "source ids".

use serde::Serialize;
use std::fmt;

macro_rules! id_type {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
        #[serde(transparent)]
        pub struct $name(pub i64);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

id_type!(
    /// `PhotoTable.id`.
    PhotoId
);
id_type!(
    /// `VideoTable.id`.
    VideoId
);
id_type!(
    /// `BackingPhotoTable.id`.
    BackingPhotoId
);
id_type!(
    /// `EventTable.id`.
    EventId
);
id_type!(
    /// `TagTable.id`.
    TagId
);
id_type!(
    /// `FaceTable.id`.
    FaceId
);
id_type!(
    /// `FaceLocationTable.id`.
    FaceLocationId
);
id_type!(
    /// `SavedSearchDBTable.id`.
    SavedSearchId
);
id_type!(
    /// `TombstoneTable.id`.
    TombstoneId
);
id_type!(
    /// `import_id`: the `time_t` at which the import batch ("roll") started. Shotwell's
    /// invalid value 0 is mapped to `None` by the reader.
    ImportId
);

/// A photo or a video — what Shotwell calls a media source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum MediaRef {
    /// A `PhotoTable` row.
    Photo(PhotoId),
    /// A `VideoTable` row.
    Video(VideoId),
}

impl MediaRef {
    /// The Shotwell source id: `thumb%016x` for photos (a historical quirk: no dash),
    /// `video-%016x` for videos. Negative ids print as 64-bit two's complement, as
    /// `printf("%016" G_GINT64_MODIFIER "x")` does.
    pub fn source_id(&self) -> String {
        match self {
            Self::Photo(id) => format!("thumb{:016x}", id.0),
            Self::Video(id) => format!("video-{:016x}", id.0),
        }
    }
}

impl fmt::Display for MediaRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.source_id())
    }
}

/// Why a source id could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SourceIdError {
    /// Neither `thumb…` nor `video-…`.
    #[error("unknown source id type in {0:?}")]
    UnknownType(String),
    /// Right prefix, but not 1–16 hexadecimal digits after it.
    #[error("malformed source id {0:?}")]
    Malformed(String),
}

/// Decodes `thumb%016x` / `video-%016x`.
///
/// Shotwell itself feeds the digits to `g_ascii_strtoll(…, 16)`, which silently turns
/// garbage into 0 (a photo that never exists); this decoder is strict instead and reports
/// anything but 1–16 hex digits as [`SourceIdError::Malformed`], so the caller can report
/// it. Upper-case digits are accepted.
pub fn parse_source_id(text: &str) -> Result<MediaRef, SourceIdError> {
    let (digits, make): (&str, fn(i64) -> MediaRef) = if let Some(rest) = text.strip_prefix("thumb")
    {
        (rest, |v| MediaRef::Photo(PhotoId(v)))
    } else if let Some(rest) = text.strip_prefix("video-") {
        (rest, |v| MediaRef::Video(VideoId(v)))
    } else {
        return Err(SourceIdError::UnknownType(text.to_owned()));
    };
    if digits.is_empty() || digits.len() > 16 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(SourceIdError::Malformed(text.to_owned()));
    }
    let value =
        u64::from_str_radix(digits, 16).map_err(|_| SourceIdError::Malformed(text.to_owned()))?;
    // Two's complement reinterpretation, the inverse of the `%016x` formatting.
    Ok(make(value.cast_signed()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_id_roundtrip() {
        let p = MediaRef::Photo(PhotoId(0x1a));
        assert_eq!(p.source_id(), "thumb000000000000001a");
        assert_eq!(parse_source_id("thumb000000000000001a"), Ok(p));
        let v = MediaRef::Video(VideoId(7));
        assert_eq!(v.source_id(), "video-0000000000000007");
        assert_eq!(parse_source_id("video-0000000000000007"), Ok(v));
        assert_eq!(
            parse_source_id("thumb00000000000000FF"),
            Ok(MediaRef::Photo(PhotoId(255)))
        );
        assert_eq!(
            MediaRef::Photo(PhotoId(-1)).source_id(),
            "thumbffffffffffffffff"
        );
        assert_eq!(
            parse_source_id("thumbffffffffffffffff"),
            Ok(MediaRef::Photo(PhotoId(-1)))
        );
    }

    #[test]
    fn source_id_errors() {
        assert!(matches!(
            parse_source_id("event-0000000000000001"),
            Err(SourceIdError::UnknownType(_))
        ));
        assert!(matches!(
            parse_source_id("video0000000000000001"),
            Err(SourceIdError::UnknownType(_))
        ));
        assert!(matches!(
            parse_source_id("thumb"),
            Err(SourceIdError::Malformed(_))
        ));
        assert!(matches!(
            parse_source_id("thumbxyz"),
            Err(SourceIdError::Malformed(_))
        ));
        assert!(matches!(
            parse_source_id("thumb00000000000000001"),
            Err(SourceIdError::Malformed(_))
        ));
        assert!(matches!(
            parse_source_id("video- 1"),
            Err(SourceIdError::Malformed(_))
        ));
    }
}
