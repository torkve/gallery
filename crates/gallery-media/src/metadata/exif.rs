//! EXIF → [`Metadata`] via kamadak-exif.

use exif::{Context, Exif, Field, In, Rational, Tag, Value};
use gallery_types::GeoPoint;
use gallery_types::media::{Orientation, Rating};
use gallery_types::time::{LocalDateTime, MAX_OFFSET_MIN, Timestamp};
use time::{Date, Month, PrimitiveDateTime, Time, UtcOffset};

use super::{CaptureTime, Metadata};

/// Default descriptions cameras write that are not real captions.
const JUNK_DESCRIPTIONS: &[&str] = &[
    "OLYMPUS DIGITAL CAMERA",
    "SONY DSC",
    "DIGITAL CAMERA",
    "KONICA MINOLTA DIGITAL CAMERA",
    "MINOLTA DIGITAL CAMERA",
    "Default",
    "default",
    "Exif_JPEG_PICTURE",
    "LEICA",
];

/// Parses a TIFF-structured EXIF block. Never fails; garbage gives an empty result.
pub fn from_tiff(tiff: Vec<u8>) -> Metadata {
    let mut reader = exif::Reader::new();
    reader.continue_on_error(true);
    let exif = match reader.read_raw(tiff) {
        Ok(e) => e,
        Err(exif::Error::PartialResult(p)) => p.into_inner().0,
        Err(_) => return Metadata::default(),
    };
    from_exif(&exif)
}

fn field(e: &Exif, tag: Tag) -> Option<&Field> {
    e.get_field(tag, In::PRIMARY)
}

fn ascii(e: &Exif, tag: Tag) -> Option<String> {
    let Value::Ascii(parts) = &field(e, tag)?.value else {
        return None;
    };
    let raw = parts.first()?;
    clean_text(&String::from_utf8_lossy(raw))
}

/// Trims NULs and whitespace; empty → `None`.
fn clean_text(s: &str) -> Option<String> {
    let t = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    (!t.is_empty()).then(|| t.to_string())
}

fn uint(e: &Exif, tag: Tag) -> Option<u32> {
    field(e, tag)?.value.get_uint(0)
}

fn rational(r: &Rational) -> Option<f64> {
    (r.denom != 0).then(|| f64::from(r.num) / f64::from(r.denom))
}

fn rationals(e: &Exif, tag: Tag) -> Option<Vec<f64>> {
    match &field(e, tag)?.value {
        Value::Rational(v) => v.iter().map(rational).collect(),
        Value::SRational(v) => v
            .iter()
            .map(|r| (r.denom != 0).then(|| f64::from(r.num) / f64::from(r.denom)))
            .collect(),
        _ => None,
    }
}

fn positive(v: Option<f64>) -> Option<f64> {
    v.filter(|x| x.is_finite() && *x > 0.0)
}

fn from_exif(e: &Exif) -> Metadata {
    let mut md = Metadata {
        orientation: uint(e, Tag::Orientation)
            .and_then(|v| u8::try_from(v).ok())
            .and_then(|v| Orientation::from_exif(v).ok()),
        camera_make: ascii(e, Tag::Make),
        camera_model: ascii(e, Tag::Model),
        lens: ascii(e, Tag::LensModel),
        iso: uint(e, Tag::PhotographicSensitivity).filter(|v| *v > 0),
        aperture: positive(rationals(e, Tag::FNumber).and_then(|v| v.first().copied())),
        shutter_s: positive(rationals(e, Tag::ExposureTime).and_then(|v| v.first().copied())),
        focal_mm: positive(rationals(e, Tag::FocalLength).and_then(|v| v.first().copied())),
        gps: gps(e),
        taken: taken(e),
        ..Metadata::default()
    };
    let w = uint(e, Tag::PixelXDimension).filter(|v| *v > 0);
    let h = uint(e, Tag::PixelYDimension).filter(|v| *v > 0);
    if let (Some(w), Some(h)) = (w, h) {
        md.width = Some(w);
        md.height = Some(h);
    }
    md.caption = ascii(e, Tag::ImageDescription)
        .filter(|d| !JUNK_DESCRIPTIONS.iter().any(|j| d.eq_ignore_ascii_case(j)));
    md.rating = e
        .get_field(Tag(Context::Tiff, 0x4746), In::PRIMARY)
        .and_then(|f| f.value.get_uint(0))
        .and_then(|v| i8::try_from(v).ok())
        .and_then(|v| Rating::new(v).ok());
    md.content_id = e
        .get_field(Tag::MakerNote, In::PRIMARY)
        .and_then(|f| match &f.value {
            Value::Undefined(note, _) => apple_content_id(note),
            _ => None,
        });
    md
}

/// Tag of the content identifier in Apple's maker note.
const APPLE_CONTENT_ID: u16 = 0x0011;

/// The Live Photo content identifier from an Apple maker note: `Apple iOS\0`, a
/// two-byte version, a byte-order mark (`MM`/`II`) and an IFD at offset 14 whose value
/// offsets count from the start of the note. `None` for any other maker note.
pub(crate) fn apple_content_id(note: &[u8]) -> Option<String> {
    let rest = note.strip_prefix(b"Apple iOS\0")?;
    let be = match rest.get(2..4)? {
        b"MM" => true,
        b"II" => false,
        _ => return None,
    };
    let u16_at = |at: usize| -> Option<u16> {
        let b: [u8; 2] = note.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if be {
            u16::from_be_bytes(b)
        } else {
            u16::from_le_bytes(b)
        })
    };
    let u32_at = |at: usize| -> Option<u32> {
        let b: [u8; 4] = note.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if be {
            u32::from_be_bytes(b)
        } else {
            u32::from_le_bytes(b)
        })
    };
    const IFD: usize = 14;
    let entries = usize::from(u16_at(IFD)?);
    (0..entries).find_map(|i| {
        let at = IFD + 2 + 12 * i;
        if u16_at(at)? != APPLE_CONTENT_ID || u16_at(at + 2)? != 2 {
            return None;
        }
        let count = usize::try_from(u32_at(at + 4)?).ok()?;
        if count > 128 {
            return None;
        }
        let value = if count <= 4 {
            note.get(at + 8..at + 8 + count)?
        } else {
            let off = usize::try_from(u32_at(at + 8)?).ok()?;
            note.get(off..off.checked_add(count)?)?
        };
        super::content_id(std::str::from_utf8(value).ok()?)
    })
}

fn gps(e: &Exif) -> Option<GeoPoint> {
    let dms = |tag: Tag| -> Option<f64> {
        let v = rationals(e, tag)?;
        let deg = *v.first()?;
        let min = v.get(1).copied().unwrap_or(0.0);
        let sec = v.get(2).copied().unwrap_or(0.0);
        Some(deg + min / 60.0 + sec / 3600.0)
    };
    let reference = |tag: Tag| ascii(e, tag).and_then(|s| s.chars().next());
    let mut lat = dms(Tag::GPSLatitude)?;
    let mut lon = dms(Tag::GPSLongitude)?;
    if matches!(reference(Tag::GPSLatitudeRef), Some('S' | 's')) {
        lat = -lat;
    }
    if matches!(reference(Tag::GPSLongitudeRef), Some('W' | 'w')) {
        lon = -lon;
    }
    // Cameras without a fix often write 0/0.
    if lat == 0.0 && lon == 0.0 {
        return None;
    }
    let alt = rationals(e, Tag::GPSAltitude)
        .and_then(|v| v.first().copied())
        .map(|a| {
            let below = field(e, Tag::GPSAltitudeRef).and_then(|f| f.value.get_uint(0)) == Some(1);
            if below { -a } else { a }
        });
    let p = GeoPoint { lat, lon, alt };
    p.validate().ok()?;
    Some(p)
}

fn taken(e: &Exif) -> Option<CaptureTime> {
    let pairs = [
        (
            Tag::DateTimeOriginal,
            Tag::OffsetTimeOriginal,
            Tag::SubSecTimeOriginal,
        ),
        (
            Tag::DateTimeDigitized,
            Tag::OffsetTimeDigitized,
            Tag::SubSecTimeDigitized,
        ),
        (Tag::DateTime, Tag::OffsetTime, Tag::SubSecTime),
    ];
    for (dt_tag, off_tag, sub_tag) in pairs {
        let Some(text) = ascii(e, dt_tag) else {
            continue;
        };
        let Some(mut local) = parse_exif_datetime(&text) else {
            continue;
        };
        if let Some(sub) = ascii(e, sub_tag)
            && let Some(ms) = subsec_ms(&sub)
            && let Ok(t) = local.replace_millisecond(ms)
        {
            local = t;
        }
        let offset_min = ascii(e, off_tag).and_then(|s| parse_offset(&s));
        return Some(capture_time(local, offset_min));
    }
    None
}

/// Builds a [`CaptureTime`] from a wall-clock time and an optional offset.
pub(crate) fn capture_time(local: PrimitiveDateTime, offset_min: Option<i16>) -> CaptureTime {
    let utc = offset_min.and_then(|m| {
        let off = UtcOffset::from_whole_seconds(i32::from(m) * 60).ok()?;
        Some(Timestamp::from_offset_date_time(local.assume_offset(off)))
    });
    CaptureTime {
        local: Some(LocalDateTime(local)),
        offset_min,
        utc,
    }
}

fn subsec_ms(s: &str) -> Option<u16> {
    let digits: String = s.chars().take_while(char::is_ascii_digit).take(3).collect();
    if digits.is_empty() {
        return None;
    }
    let v: u16 = digits.parse().ok()?;
    Some(v * 10u16.pow(3 - digits.len() as u32))
}

/// Parses `±HH:MM` (also `±HHMM`, `Z`).
pub(crate) fn parse_offset(s: &str) -> Option<i16> {
    let s = s.trim();
    if s == "Z" {
        return Some(0);
    }
    let (sign, rest) = match s.as_bytes().first()? {
        b'+' => (1i16, &s[1..]),
        b'-' => (-1i16, &s[1..]),
        _ => return None,
    };
    let digits: String = rest.chars().filter(char::is_ascii_digit).collect();
    if digits.len() != 4 || rest.len() > 5 {
        return None;
    }
    let h: i16 = digits[..2].parse().ok()?;
    let m: i16 = digits[2..].parse().ok()?;
    if m >= 60 {
        return None;
    }
    let total = sign * (h * 60 + m);
    (total.abs() <= MAX_OFFSET_MIN).then_some(total)
}

/// Parses `YYYY:MM:DD HH:MM:SS` (EXIF) and the common deviations (`-` date separators,
/// `T`, missing seconds). All-zero or out-of-range dates give `None`.
pub fn parse_exif_datetime(s: &str) -> Option<PrimitiveDateTime> {
    // Digit groups, each with the character that precedes it. A sixth group is the
    // seconds only when it follows a `:`; otherwise (`13:45+03:00`) the seconds were
    // omitted and the group already belongs to the zone designator.
    let mut nums: Vec<u32> = Vec::with_capacity(6);
    let mut rest = s;
    while nums.len() < 6 {
        let Some(start) = rest.find(|c: char| c.is_ascii_digit()) else {
            break;
        };
        let sep = rest[..start].chars().next_back();
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(tail.len());
        if nums.len() == 5 && sep != Some(':') {
            break;
        }
        nums.push(tail[..end].parse::<u32>().ok()?);
        rest = &tail[end..];
    }
    if nums.len() < 5 {
        return None;
    }
    let year = i32::try_from(nums[0]).ok()?;
    if !(1800..=9999).contains(&year) {
        return None;
    }
    let month = Month::try_from(u8::try_from(nums[1]).ok()?).ok()?;
    let date = Date::from_calendar_date(year, month, u8::try_from(nums[2]).ok()?).ok()?;
    // A leap second (`60`) is kept as the last second of its minute; anything above
    // is not a time.
    let sec = match nums.get(5).copied().unwrap_or(0) {
        60 => 59,
        s => s,
    };
    let time = Time::from_hms(
        u8::try_from(nums[3]).ok()?,
        u8::try_from(nums[4]).ok()?,
        u8::try_from(sec).ok()?,
    )
    .ok()?;
    Some(PrimitiveDateTime::new(date, time))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An Apple maker note as iOS writes it (big-endian), with `entries` before the
    /// content identifier.
    fn apple_note(id: &[u8], le: bool) -> Vec<u8> {
        let u16b = |v: u16| if le { v.to_le_bytes() } else { v.to_be_bytes() };
        let u32b = |v: u32| if le { v.to_le_bytes() } else { v.to_be_bytes() };
        let mut n = b"Apple iOS\0\0\x01".to_vec();
        n.extend_from_slice(if le { b"II" } else { b"MM" });
        n.extend(u16b(2));
        // 0x0001 SLONG 1, then 0x0011 ASCII at an offset after the IFD.
        n.extend(u16b(0x0001));
        n.extend(u16b(9));
        n.extend(u32b(1));
        n.extend(u32b(14));
        n.extend(u16b(0x0011));
        n.extend(u16b(2));
        n.extend(u32b(u32::try_from(id.len()).unwrap()));
        let off = 14 + 2 + 2 * 12 + 4;
        n.extend(u32b(u32::try_from(off).unwrap()));
        n.extend(u32b(0));
        n.extend_from_slice(id);
        n
    }

    #[test]
    fn apple_maker_note_content_identifier() {
        let id = b"1745e022-9712-43c7-b024-f308ec6413cb\0";
        for le in [false, true] {
            assert_eq!(
                apple_content_id(&apple_note(id, le)).as_deref(),
                Some("1745E022-9712-43C7-B024-F308EC6413CB")
            );
        }
        // Other maker notes, truncated notes, offsets past the end, junk values.
        assert_eq!(apple_content_id(b"Nikon\0\x02\x10\0\0MM\0\0"), None);
        let full = apple_note(id, false);
        for cut in [0, 10, 14, 16, 30, full.len() - 5] {
            assert_eq!(apple_content_id(&full[..cut]), None, "cut at {cut}");
        }
        assert_eq!(apple_content_id(&apple_note(b"not a uuid!\0", false)), None);
        let mut bad_off = full.clone();
        let at = 14 + 2 + 12 + 8;
        bad_off[at..at + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(apple_content_id(&bad_off), None);
    }

    #[test]
    fn datetime_parsing() {
        assert!(parse_exif_datetime("2021:07:04 13:45:10").is_some());
        assert!(parse_exif_datetime("2021-07-04T13:45").is_some());
        assert!(parse_exif_datetime("0000:00:00 00:00:00").is_none());
        assert!(parse_exif_datetime("    :  :     :  :  ").is_none());
        assert!(parse_exif_datetime("2021:13:04 13:45:10").is_none());
        // Seconds: a leap second becomes 59, anything above 60 is rejected.
        let leap = parse_exif_datetime("2016:12:31 23:59:60").unwrap();
        assert_eq!((leap.hour(), leap.minute(), leap.second()), (23, 59, 59));
        assert!(parse_exif_datetime("2021:07:04 13:45:61").is_none());
        assert!(parse_exif_datetime("2021:07:04 13:45:99").is_none());
        // Without seconds, the zone's hour is not taken for the seconds.
        for (text, sec) in [
            ("2021-07-04T13:45+03:00", 0),
            ("2021-07-04T13:45-05:00", 0),
            ("2021-07-04T13:45:10+03:00", 10),
            ("2021-07-04T13:45:10.5Z", 10),
        ] {
            let t = parse_exif_datetime(text).unwrap();
            assert_eq!((t.hour(), t.minute(), t.second()), (13, 45, sec), "{text}");
        }
        assert_eq!(parse_offset("+03:00"), Some(180));
        assert_eq!(parse_offset("-0530"), Some(-330));
        assert_eq!(parse_offset("+99:00"), None);
        assert_eq!(parse_offset("garbage"), None);
        assert_eq!(subsec_ms("25"), Some(250));
        assert_eq!(subsec_ms("123456"), Some(123));
    }
}
