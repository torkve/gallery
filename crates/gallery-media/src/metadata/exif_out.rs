//! The EXIF block copied into rendered exports (`include_metadata`).
//!
//! The source's EXIF fields are read by a bounded walker of IFD0 and its Exif and GPS
//! IFDs, filtered, corrected for the rendered pixels and re-encoded with
//! kamadak-exif's writer:
//!
//! * only the primary image's IFD0, Exif and GPS fields are read; the thumbnail IFD
//!   (the embedded thumbnail would show the unedited image) and the Interoperability
//!   IFD are dropped;
//! * a value larger than [`MAX_VALUE`] is dropped, and so is every value once
//!   [`MAX_TOTAL`] bytes are kept; each tag is read once;
//! * IFD0 keeps descriptive tags only (description, make, model, resolution, software,
//!   date, artist, copyright): image-structure tags (size, strips, tiles, compression,
//!   sub-IFDs of a RAW, …), colour tags and embedded profiles describe the source's
//!   pixels, not the render's;
//! * `Orientation` is 1 (the render applies the orientation), `PixelXDimension` /
//!   `PixelYDimension` are the output's size and `ColorSpace` is sRGB (renders are
//!   converted to sRGB);
//! * the maker note (its internal offsets often point into the original file), tags
//!   about the source's compression and pixel coordinates (`SubjectArea`,
//!   `SubjectLocation`), and tags unknown to kamadak-exif are dropped;
//! * capture time and location come from the library ([`ExifFacts`]): the file's date
//!   tags are kept only when its `DateTimeOriginal` and `OffsetTimeOriginal` equal the
//!   library's, else they are replaced by the library's; the file's GPS IFD is kept
//!   only when its position equals the library's, else it is replaced by the library's
//!   position, or dropped when the item has none.

use std::borrow::Cow;
use std::collections::HashSet;
use std::io::Cursor;
use std::path::Path;

use exif::{Context, Field, In, Rational, Tag, Value};
use gallery_types::GeoPoint;
use gallery_types::media::MediaFormat;
use gallery_types::time::LocalDateTime;
use serde::{Deserialize, Serialize};

use crate::limits::Limits;
use crate::sniff;
use crate::{isobmff, jpeg, tiff};

/// Largest TIFF block a JPEG APP1 segment holds (65 535 − length − `Exif\0\0`).
pub const MAX_JPEG_EXIF: usize = 65_535 - 2 - 6;

/// Largest single value read from the source.
pub const MAX_VALUE: usize = 64 * 1024;

/// Largest total of the values read from the source.
pub const MAX_TOTAL: usize = 256 * 1024;

/// Most NUL-separated strings an ASCII value may hold.
const MAX_ASCII_PARTS: usize = 8;

/// IFD0 tags that describe the photo rather than the stored pixels.
const KEPT_TIFF_TAGS: [Tag; 10] = [
    Tag::ImageDescription,
    Tag::Make,
    Tag::Model,
    Tag::XResolution,
    Tag::YResolution,
    Tag::ResolutionUnit,
    Tag::Software,
    Tag::DateTime,
    Tag::Artist,
    Tag::Copyright,
];

/// Exif-IFD tags that are left out (or replaced below).
const DROPPED_EXIF_TAGS: [Tag; 10] = [
    Tag::MakerNote,
    Tag::ComponentsConfiguration,
    Tag::CompressedBitsPerPixel,
    Tag::SubjectArea,
    Tag::SubjectLocation,
    Tag::Gamma,
    Tag::ColorSpace,
    Tag::PixelXDimension,
    Tag::PixelYDimension,
    Tag::InteropIFDPointer,
];

/// Date tags replaced together when the library's capture time differs from the file's.
const DATE_TAGS: [Tag; 11] = [
    Tag::DateTime,
    Tag::DateTimeOriginal,
    Tag::DateTimeDigitized,
    Tag::OffsetTime,
    Tag::OffsetTimeOriginal,
    Tag::OffsetTimeDigitized,
    Tag::SubSecTime,
    Tag::SubSecTimeOriginal,
    Tag::SubSecTimeDigitized,
    Tag::GPSDateStamp,
    Tag::GPSTimeStamp,
];

/// The library's capture time and location of an item, which win over the file's.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct ExifFacts {
    /// Wall-clock capture time; `None` drops the file's date tags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken: Option<LocalDateTime>,
    /// UTC offset of `taken` in minutes, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_min: Option<i16>,
    /// Position; `None` drops the file's GPS tags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<GeoPoint>,
}

impl ExifFacts {
    /// A stable 64-bit digest (FNV-1a) of the facts, for cache keys.
    pub fn digest(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut eat = |bytes: &[u8]| {
            for &b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        };
        match self.taken {
            Some(t) => eat(exif_datetime(t).as_bytes()),
            None => eat(b"-"),
        }
        match self.offset_min {
            Some(o) => eat(&o.to_le_bytes()),
            None => eat(b"-"),
        }
        match self.location {
            Some(p) => {
                eat(&p.lat.to_bits().to_le_bytes());
                eat(&p.lon.to_bits().to_le_bytes());
                eat(&p.alt.map_or(u64::MAX, f64::to_bits).to_le_bytes());
            }
            None => eat(b"-"),
        }
        h
    }
}

/// `YYYY:MM:DD HH:MM:SS`.
fn exif_datetime(t: LocalDateTime) -> String {
    let d = t.0;
    format!(
        "{:04}:{:02}:{:02} {:02}:{:02}:{:02}",
        d.year(),
        u8::from(d.month()),
        d.day(),
        d.hour(),
        d.minute(),
        d.second()
    )
}

/// `±HH:MM`.
fn exif_offset(min: i16) -> String {
    let sign = if min < 0 { '-' } else { '+' };
    let m = min.unsigned_abs();
    format!("{sign}{:02}:{:02}", m / 60, m % 60)
}

/// The source's EXIF fields worth copying into a render.
#[derive(Debug, Clone)]
pub struct SourceExif {
    fields: Vec<Field>,
    little_endian: bool,
}

/// Bounded reader of a TIFF structure.
struct Walker<'a> {
    data: &'a [u8],
    le: bool,
}

impl Walker<'_> {
    fn u16_at(&self, at: usize) -> Option<u16> {
        let b: [u8; 2] = self.data.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if self.le {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    }

    fn u32_at(&self, at: usize) -> Option<u32> {
        let b: [u8; 4] = self.data.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if self.le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    }

    /// Reads the kept fields of the IFD at `at` into `out`; returns the Exif and GPS
    /// IFD offsets it points to.
    fn ifd(&self, at: usize, ctx: Context, out: &mut Collected) -> (Option<usize>, Option<usize>) {
        let (mut exif_ifd, mut gps_ifd) = (None, None);
        let Some(count) = self.u16_at(at) else {
            return (None, None);
        };
        for i in 0..usize::from(count) {
            let e = at + 2 + 12 * i;
            let (Some(number), Some(typ), Some(n)) =
                (self.u16_at(e), self.u16_at(e + 2), self.u32_at(e + 4))
            else {
                break;
            };
            if ctx == Context::Tiff && matches!(number, 0x8769 | 0x8825) {
                let ptr = self.u32_at(e + 8).map(|p| p as usize);
                if number == 0x8769 {
                    exif_ifd = exif_ifd.or(ptr);
                } else {
                    gps_ifd = gps_ifd.or(ptr);
                }
                continue;
            }
            let tag = Tag(ctx, number);
            if !keep(tag) || out.seen.contains(&tag) {
                continue;
            }
            let Some(unit) = unit_len(typ) else {
                continue;
            };
            let Some(len) = (n as usize).checked_mul(unit) else {
                continue;
            };
            if len > MAX_VALUE || len > MAX_TOTAL - out.total {
                continue;
            }
            let bytes = if len <= 4 {
                self.data.get(e + 8..e + 8 + len)
            } else {
                self.u32_at(e + 8)
                    .and_then(|o| self.data.get(o as usize..(o as usize).checked_add(len)?))
            };
            let Some(value) = bytes.and_then(|b| decode(typ, b, self.le)) else {
                continue;
            };
            out.seen.insert(tag);
            out.total += len;
            out.fields.push(Field {
                tag,
                ifd_num: In::PRIMARY,
                value,
            });
        }
        (exif_ifd, gps_ifd)
    }
}

#[derive(Default)]
struct Collected {
    fields: Vec<Field>,
    seen: HashSet<Tag>,
    total: usize,
}

/// Bytes per value of a TIFF field type.
fn unit_len(typ: u16) -> Option<usize> {
    match typ {
        1 | 2 | 6 | 7 => Some(1),
        3 | 8 => Some(2),
        4 | 9 | 11 => Some(4),
        5 | 10 | 12 => Some(8),
        _ => None,
    }
}

/// Decodes a field value of type `typ` from its bytes.
fn decode(typ: u16, b: &[u8], le: bool) -> Option<Value> {
    let u16s = || {
        b.as_chunks::<2>()
            .0
            .iter()
            .map(|&a| {
                if le {
                    u16::from_le_bytes(a)
                } else {
                    u16::from_be_bytes(a)
                }
            })
            .collect::<Vec<_>>()
    };
    let u32s = || {
        b.as_chunks::<4>()
            .0
            .iter()
            .map(|&a| {
                if le {
                    u32::from_le_bytes(a)
                } else {
                    u32::from_be_bytes(a)
                }
            })
            .collect::<Vec<_>>()
    };
    let pairs = |v: Vec<u32>| {
        v.as_chunks::<2>()
            .0
            .iter()
            .map(|&[a, b]| (a, b))
            .collect::<Vec<_>>()
    };
    Some(match typ {
        1 => Value::Byte(b.to_vec()),
        2 => {
            // Cameras pad text to a fixed width with NULs: the whole trailing run is
            // padding. A real ASCII value then holds one string, rarely a few.
            let end = b.iter().rposition(|&c| c != 0).map_or(0, |i| i + 1);
            let b = &b[..end];
            if b.iter().filter(|&&c| c == 0).count() >= MAX_ASCII_PARTS {
                return None;
            }
            Value::Ascii(b.split(|&c| c == 0).map(<[u8]>::to_vec).collect())
        }
        3 => Value::Short(u16s()),
        4 => Value::Long(u32s()),
        5 => Value::Rational(
            pairs(u32s())
                .into_iter()
                .map(|(num, denom)| Rational { num, denom })
                .collect(),
        ),
        6 => Value::SByte(b.iter().map(|&x| x as i8).collect()),
        7 => Value::Undefined(b.to_vec(), 0),
        8 => Value::SShort(u16s().into_iter().map(|x| x as i16).collect()),
        9 => Value::SLong(u32s().into_iter().map(|x| x as i32).collect()),
        10 => Value::SRational(
            pairs(u32s())
                .into_iter()
                .map(|(num, denom)| exif::SRational {
                    num: num as i32,
                    denom: denom as i32,
                })
                .collect(),
        ),
        11 => Value::Float(u32s().into_iter().map(f32::from_bits).collect()),
        12 => Value::Double(
            b.as_chunks::<8>()
                .0
                .iter()
                .map(|&a| {
                    f64::from_bits(if le {
                        u64::from_le_bytes(a)
                    } else {
                        u64::from_be_bytes(a)
                    })
                })
                .collect(),
        ),
        _ => return None,
    })
}

/// Whether a source tag is copied (see the module docs).
fn keep(tag: Tag) -> bool {
    if tag.description().is_none() {
        return false;
    }
    match tag.context() {
        Context::Tiff => KEPT_TIFF_TAGS.contains(&tag),
        Context::Exif => !DROPPED_EXIF_TAGS.contains(&tag),
        Context::Gps => true,
        _ => false,
    }
}

fn ascii(fields: &[Field], tag: Tag) -> Option<&[u8]> {
    match &fields.iter().find(|f| f.tag == tag)?.value {
        Value::Ascii(v) => v.first().map(Vec::as_slice),
        _ => None,
    }
}

/// Signed degrees of a GPS coordinate and its reference (`N`/`S`, `E`/`W`).
fn gps_degrees(fields: &[Field], value: Tag, reference: Tag) -> Option<f64> {
    let Value::Rational(r) = &fields.iter().find(|f| f.tag == value)?.value else {
        return None;
    };
    let part = |i: usize| {
        r.get(i)
            .filter(|x| x.denom != 0)
            .map_or(0.0, Rational::to_f64)
    };
    let deg = part(0) + part(1) / 60.0 + part(2) / 3600.0;
    let negative = matches!(ascii(fields, reference), Some(b"S" | b"W"));
    Some(if negative { -deg } else { deg })
}

/// Degrees, minutes and seconds (to 1/10 000 s) of `|v|`.
fn dms(v: f64) -> Vec<Rational> {
    // Rounded once, in units of 1/10 000 s, so seconds never reach 60.
    const UNIT: u64 = 10_000;
    let total = (v.abs() * 3600.0 * UNIT as f64).round() as u64;
    let deg = total / (3600 * UNIT);
    let min = total % (3600 * UNIT) / (60 * UNIT);
    let sec = total % (60 * UNIT);
    vec![
        Rational {
            num: deg as u32,
            denom: 1,
        },
        Rational {
            num: min as u32,
            denom: 1,
        },
        Rational {
            num: sec as u32,
            denom: UNIT as u32,
        },
    ]
}

/// Signed altitude in metres of the GPS fields, when recorded.
fn gps_altitude(fields: &[Field]) -> Option<f64> {
    let Value::Rational(r) = &fields.iter().find(|f| f.tag == Tag::GPSAltitude)?.value else {
        return None;
    };
    let a = r.first().filter(|x| x.denom != 0)?.to_f64();
    let below = fields
        .iter()
        .find(|f| f.tag == Tag::GPSAltitudeRef)
        .and_then(|f| f.value.get_uint(0))
        == Some(1);
    Some(if below { -a } else { a })
}

fn field(tag: Tag, value: Value) -> Field {
    Field {
        tag,
        ifd_num: In::PRIMARY,
        value,
    }
}

impl SourceExif {
    /// Reads a TIFF-structured EXIF block (any header magic: RW2 and ORF use their
    /// own); `None` when it holds no usable field. Reads at most [`MAX_TOTAL`] bytes of
    /// values.
    pub fn parse(tiff: &[u8]) -> Option<Self> {
        let le = match tiff.get(..2)? {
            b"II" => true,
            b"MM" => false,
            _ => return None,
        };
        let w = Walker { data: tiff, le };
        let mut out = Collected::default();
        let ifd0 = w.u32_at(4)? as usize;
        let (exif_ifd, gps_ifd) = w.ifd(ifd0, Context::Tiff, &mut out);
        if let Some(at) = exif_ifd {
            w.ifd(at, Context::Exif, &mut out);
        }
        if let Some(at) = gps_ifd {
            w.ifd(at, Context::Gps, &mut out);
        }
        (!out.fields.is_empty()).then_some(Self {
            fields: out.fields,
            little_endian: le,
        })
    }

    /// The fields that are copied (for tests and diagnostics).
    pub fn fields(&self) -> &[Field] {
        &self.fields
    }

    /// The TIFF-structured block (no `Exif\0\0` prefix) for a render of
    /// `width × height` pixels, with the capture time and location of `facts`.
    pub fn for_output(&self, width: u32, height: u32, facts: &ExifFacts) -> Option<Vec<u8>> {
        let mut fields: Vec<&Field> = self.fields.iter().collect();
        let mut added = vec![
            field(Tag::Orientation, Value::Short(vec![1])),
            field(Tag::ColorSpace, Value::Short(vec![1])),
            field(Tag::PixelXDimension, Value::Long(vec![width])),
            field(Tag::PixelYDimension, Value::Long(vec![height])),
        ];
        if !self.fields.iter().any(|f| f.tag == Tag::ExifVersion) {
            added.push(field(
                Tag::ExifVersion,
                Value::Undefined(b"0232".to_vec(), 0),
            ));
        }

        let taken = facts.taken.map(exif_datetime);
        let offset = facts.offset_min.map(exif_offset);
        let file_taken = ascii(&self.fields, Tag::DateTimeOriginal);
        let file_offset = ascii(&self.fields, Tag::OffsetTimeOriginal);
        let same_time = taken.is_some()
            && file_taken == taken.as_deref().map(str::as_bytes)
            && file_offset == offset.as_deref().map(str::as_bytes);
        if !same_time {
            fields.retain(|f| !DATE_TAGS.contains(&f.tag));
            if let Some(t) = taken {
                added.push(field(
                    Tag::DateTimeOriginal,
                    Value::Ascii(vec![t.into_bytes()]),
                ));
                if let Some(o) = offset {
                    added.push(field(
                        Tag::OffsetTimeOriginal,
                        Value::Ascii(vec![o.into_bytes()]),
                    ));
                }
            }
        }

        let file_position = gps_degrees(&self.fields, Tag::GPSLatitude, Tag::GPSLatitudeRef).zip(
            gps_degrees(&self.fields, Tag::GPSLongitude, Tag::GPSLongitudeRef),
        );
        let same_altitude = match (
            facts.location.and_then(|p| p.alt),
            gps_altitude(&self.fields),
        ) {
            (None, None) => true,
            (Some(a), Some(b)) => (a - b).abs() < 0.01,
            _ => false,
        };
        let same_place = match (facts.location, file_position) {
            (Some(p), Some((lat, lon))) => {
                (p.lat - lat).abs() < 1e-6 && (p.lon - lon).abs() < 1e-6 && same_altitude
            }
            _ => false,
        };
        if !same_place {
            fields.retain(|f| f.tag.context() != Context::Gps);
            if let Some(p) = facts.location {
                let reference = |s: &str| Value::Ascii(vec![s.as_bytes().to_vec()]);
                added.push(field(Tag::GPSVersionID, Value::Byte(vec![2, 3, 0, 0])));
                added.push(field(
                    Tag::GPSLatitudeRef,
                    reference(if p.lat < 0.0 { "S" } else { "N" }),
                ));
                added.push(field(Tag::GPSLatitude, Value::Rational(dms(p.lat))));
                added.push(field(
                    Tag::GPSLongitudeRef,
                    reference(if p.lon < 0.0 { "W" } else { "E" }),
                ));
                added.push(field(Tag::GPSLongitude, Value::Rational(dms(p.lon))));
                // Written in centimetres as a u32 rational; an altitude that does not
                // fit is left out rather than capped.
                let centimetres = |a: f64| (a.abs() * 100.0).round();
                let fits = |a: &f64| a.is_finite() && centimetres(*a) <= f64::from(u32::MAX);
                if let Some(alt) = p.alt.filter(fits) {
                    added.push(field(
                        Tag::GPSAltitudeRef,
                        Value::Byte(vec![u8::from(alt < 0.0)]),
                    ));
                    added.push(field(
                        Tag::GPSAltitude,
                        Value::Rational(vec![Rational {
                            num: centimetres(alt) as u32,
                            denom: 100,
                        }]),
                    ));
                }
            }
        }

        let mut w = exif::experimental::Writer::new();
        for f in fields.into_iter().chain(&added) {
            w.push_field(f);
        }
        let mut out = Cursor::new(Vec::new());
        w.write(&mut out, self.little_endian).ok()?;
        Some(out.into_inner())
    }
}

/// The TIFF-structured EXIF block of an in-memory still image, found the same way as
/// for metadata extraction ([`super::image_metadata_from_bytes`]); borrowed from
/// `data` where it lies in it.
pub fn exif_block(data: &[u8], format: MediaFormat) -> Option<Cow<'_, [u8]>> {
    match format {
        MediaFormat::Jpeg => {
            let r = jpeg::scan(data)?.exif?;
            data.get(r).map(Cow::Borrowed)
        }
        MediaFormat::Raw => raw_exif(data),
        MediaFormat::Tiff => Some(Cow::Borrowed(data)),
        MediaFormat::Heif | MediaFormat::Avif => isobmff::parse(data)?.exif.map(Cow::Owned),
        MediaFormat::Png | MediaFormat::Webp | MediaFormat::Gif | MediaFormat::Bmp => {
            use image::ImageDecoder;
            let reader = image::ImageReader::new(Cursor::new(data))
                .with_guessed_format()
                .ok()?;
            let exif = reader.into_decoder().ok()?.exif_metadata().ok()??;
            Some(Cow::Owned(match exif.strip_prefix(b"Exif\0\0") {
                Some(t) => t.to_vec(),
                None => exif,
            }))
        }
        _ => None,
    }
}

fn raw_exif(data: &[u8]) -> Option<Cow<'_, [u8]>> {
    if data.starts_with(b"FUJIFILMCCD-RAW") {
        return tiff::raf_exif(data).map(Cow::Borrowed);
    }
    // Some RAWs keep the full EXIF only inside the embedded JPEG.
    let has_exif = SourceExif::parse(data)
        .is_some_and(|e| e.fields.iter().any(|f| f.tag.context() == Context::Exif));
    if !has_exif
        && let Some(p) = tiff::largest_preview(data)
        && let Some(j) = data.get(p.range.clone())
        && let Some(r) = jpeg::scan(j).and_then(|i| i.exif)
        && let Some(e) = j.get(r)
    {
        return Some(Cow::Borrowed(e));
    }
    Some(Cow::Borrowed(data))
}

/// The EXIF of the still image at `path` (read within `limits`), if it has any.
/// Best-effort: an unreadable or unrecognised file has none.
pub fn read_source_exif(path: &Path, limits: &Limits) -> Option<SourceExif> {
    let sniffed = sniff::sniff_path(path).ok()??;
    let data = limits.read_checked(path).ok()?;
    SourceExif::parse(&exif_block(&data, sniffed.format)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{self, ExifSpec, Ifd, TiffBuilder, Val, tag};

    fn reparse(tiff: Vec<u8>) -> exif::Exif {
        exif::Reader::new().read_raw(tiff).unwrap()
    }

    fn spec_exif(spec: &ExifSpec) -> SourceExif {
        SourceExif::parse(&fixtures::exif_tiff(spec)).unwrap()
    }

    /// The facts the default [`ExifSpec`] records (time, offset, position).
    fn file_facts() -> ExifFacts {
        ExifFacts {
            taken: Some("2021-07-04T13:45:10".parse().unwrap()),
            offset_min: Some(180),
            location: Some(GeoPoint {
                lat: 59.0 + 56.0 / 60.0 + 24.0 / 3600.0,
                lon: 30.0 + 18.0 / 60.0 + 36.0 / 3600.0,
                alt: Some(12.5),
            }),
        }
    }

    #[test]
    fn copies_descriptive_fields_and_fixes_the_rest() {
        let spec = ExifSpec {
            orientation: 6,
            apple_content_id: Some("ABC"),
            ..ExifSpec::default()
        };
        // IFD0 with image-structure tags plus a thumbnail IFD.
        let ifd0 = fixtures::exif_ifd0(&spec)
            .with(tag::IMAGE_WIDTH, Val::Long(vec![4000]))
            .with(tag::IMAGE_LENGTH, Val::Long(vec![3000]))
            .with(tag::COMPRESSION, Val::Short(vec![6]))
            .then(
                Ifd::new()
                    .with(tag::COMPRESSION, Val::Short(vec![6]))
                    .with(
                        tag::JPEG_IF_OFFSET,
                        Val::BlobOffset(vec![0xff, 0xd8, 0xff, 0xd9]),
                    )
                    .with(tag::JPEG_IF_LENGTH, Val::Long(vec![4])),
            );
        let src = SourceExif::parse(&TiffBuilder::default().build(&ifd0)).unwrap();
        let e = reparse(src.for_output(300, 200, &file_facts()).unwrap());
        let get = |t: Tag| e.get_field(t, In::PRIMARY).map(|f| f.value.clone());
        assert_eq!(get(Tag::Orientation).unwrap().get_uint(0), Some(1));
        assert_eq!(get(Tag::PixelXDimension).unwrap().get_uint(0), Some(300));
        assert_eq!(get(Tag::PixelYDimension).unwrap().get_uint(0), Some(200));
        assert_eq!(get(Tag::ColorSpace).unwrap().get_uint(0), Some(1));
        assert!(get(Tag::Make).is_some());
        assert!(get(Tag::ExifVersion).is_some());
        // Unchanged time and place: the file's own tags stay.
        assert!(get(Tag::SubSecTimeOriginal).is_some());
        assert!(get(Tag::GPSAltitude).is_some());
        for gone in [
            Tag::ImageWidth,
            Tag::ImageLength,
            Tag::Compression,
            Tag::MakerNote,
        ] {
            assert!(get(gone).is_none(), "{gone}");
        }
        assert!(e.fields().all(|f| f.ifd_num == In::PRIMARY));
        assert!(
            e.get_field(Tag::JPEGInterchangeFormat, In::THUMBNAIL)
                .is_none()
        );
    }

    #[test]
    fn the_library_time_and_place_win() {
        let src = spec_exif(&ExifSpec::default());
        let out = |facts: ExifFacts| reparse(src.for_output(10, 10, &facts).unwrap());
        let text = |e: &exif::Exif, t: Tag| match &e.get_field(t, In::PRIMARY)?.value {
            Value::Ascii(v) => v.first().map(|s| String::from_utf8_lossy(s).into_owned()),
            other => Some(format!("{other:?}")),
        };
        // A cleared location drops the GPS tags; no time drops the dates.
        let e = out(ExifFacts::default());
        assert!(e.fields().all(|f| f.tag.context() != Context::Gps));
        assert_eq!(text(&e, Tag::DateTimeOriginal), None);
        assert_eq!(text(&e, Tag::SubSecTimeOriginal), None);
        // A shifted time replaces the date tags.
        let shifted = ExifFacts {
            taken: Some("2021-07-04T12:45:10".parse().unwrap()),
            offset_min: Some(120),
            ..file_facts()
        };
        let e = out(shifted);
        assert_eq!(
            text(&e, Tag::DateTimeOriginal).as_deref(),
            Some("2021:07:04 12:45:10")
        );
        assert_eq!(text(&e, Tag::OffsetTimeOriginal).as_deref(), Some("+02:00"));
        assert_eq!(text(&e, Tag::SubSecTimeOriginal), None);
        assert!(text(&e, Tag::GPSAltitude).is_some(), "same place: kept");
        // A manually set location replaces the GPS tags.
        let moved = ExifFacts {
            location: Some(GeoPoint {
                lat: -33.8568,
                lon: 151.2153,
                alt: None,
            }),
            ..file_facts()
        };
        let e = out(moved);
        let fields: Vec<Field> = e.fields().cloned().collect();
        let lat = gps_degrees(&fields, Tag::GPSLatitude, Tag::GPSLatitudeRef).unwrap();
        let lon = gps_degrees(&fields, Tag::GPSLongitude, Tag::GPSLongitudeRef).unwrap();
        assert!((lat + 33.8568).abs() < 1e-6 && (lon - 151.2153).abs() < 1e-6);
        assert_eq!(text(&e, Tag::GPSAltitude), None);
        assert!(
            text(&e, Tag::SubSecTimeOriginal).is_some(),
            "same time: kept"
        );
        // Digests tell the facts apart.
        assert_ne!(shifted.digest(), moved.digest());
        assert_ne!(ExifFacts::default().digest(), file_facts().digest());
        assert_eq!(file_facts().digest(), file_facts().digest());
    }

    #[test]
    fn altitude_references_and_every_date_tag_follow_the_library() {
        let src = spec_exif(&ExifSpec::default());
        let out = |facts: ExifFacts| reparse(src.for_output(10, 10, &facts).unwrap());
        let alt_of = |e: &exif::Exif| {
            let fields: Vec<Field> = e.fields().cloned().collect();
            gps_altitude(&fields)
        };
        let base = file_facts();
        let with_alt = |alt| ExifFacts {
            location: base.location.map(|p| GeoPoint { alt, ..p }),
            ..base
        };
        // Same position, changed altitude: rewritten; cleared altitude: gone.
        assert_eq!(alt_of(&out(with_alt(Some(100.0)))), Some(100.0));
        // An altitude too large for the EXIF rational is left out, not capped.
        assert_eq!(alt_of(&out(with_alt(Some(5.0e7)))), None);
        // The limit is the last centimetre count a u32 holds.
        assert_eq!(
            alt_of(&out(with_alt(Some(42_949_672.95)))),
            Some(42_949_672.95)
        );
        assert_eq!(alt_of(&out(with_alt(Some(42_949_672.96)))), None);
        assert_eq!(alt_of(&out(with_alt(None))), None);
        assert_eq!(alt_of(&out(base)), Some(12.5));
        // Southern/western hemispheres and below sea level round-trip.
        let e = out(ExifFacts {
            location: Some(GeoPoint {
                lat: -33.8568,
                lon: -70.6483,
                alt: Some(-12.25),
            }),
            ..base
        });
        let fields: Vec<Field> = e.fields().cloned().collect();
        let lat = gps_degrees(&fields, Tag::GPSLatitude, Tag::GPSLatitudeRef).unwrap();
        let lon = gps_degrees(&fields, Tag::GPSLongitude, Tag::GPSLongitudeRef).unwrap();
        assert!((lat + 33.8568).abs() < 1e-6 && (lon + 70.6483).abs() < 1e-6);
        assert_eq!(ascii(&fields, Tag::GPSLatitudeRef), Some(&b"S"[..]));
        assert_eq!(ascii(&fields, Tag::GPSLongitudeRef), Some(&b"W"[..]));
        assert_eq!(gps_altitude(&fields), Some(-12.25));

        // A source with every date tag: a changed time leaves only the library's.
        let exif = Ifd::new()
            .with(0x9003, Val::Ascii("2021:07:04 13:45:10".into()))
            .with(0x9004, Val::Ascii("2021:07:04 13:45:10".into()))
            .with(0x9010, Val::Ascii("+03:00".into()))
            .with(0x9011, Val::Ascii("+03:00".into()))
            .with(0x9012, Val::Ascii("+03:00".into()))
            .with(0x9291, Val::Ascii("25".into()));
        let gps = Ifd::new()
            .with(tag::GPS_LAT_REF, Val::Ascii("N".into()))
            .with(tag::GPS_LAT, Val::Rational(vec![(59, 1), (56, 1), (24, 1)]))
            .with(tag::GPS_LON_REF, Val::Ascii("E".into()))
            .with(tag::GPS_LON, Val::Rational(vec![(30, 1), (18, 1), (36, 1)]))
            .with(0x001d, Val::Ascii("2021:07:04".into()));
        let ifd0 = Ifd::new()
            .with(tag::MAKE, Val::Ascii("Cam".into()))
            .with(tag::DATE_TIME, Val::Ascii("2021:07:04 13:45:10".into()))
            .with(tag::EXIF_IFD, Val::Ifds(vec![exif]))
            .with(tag::GPS_IFD, Val::Ifds(vec![gps]));
        let src = SourceExif::parse(&TiffBuilder::default().build(&ifd0)).unwrap();
        let facts = ExifFacts {
            taken: Some("2021-07-04T12:45:10".parse().unwrap()),
            offset_min: Some(120),
            location: base.location.map(|p| GeoPoint { alt: None, ..p }),
        };
        let e = reparse(src.for_output(10, 10, &facts).unwrap());
        let fields: Vec<Field> = e.fields().cloned().collect();
        for gone in [
            Tag::DateTime,
            Tag::DateTimeDigitized,
            Tag::OffsetTime,
            Tag::OffsetTimeDigitized,
            Tag::SubSecTimeOriginal,
            Tag::GPSDateStamp,
        ] {
            assert!(fields.iter().all(|f| f.tag != gone), "{gone}");
        }
        assert_eq!(
            ascii(&fields, Tag::DateTimeOriginal),
            Some(&b"2021:07:04 12:45:10"[..])
        );
        assert_eq!(
            ascii(&fields, Tag::OffsetTimeOriginal),
            Some(&b"+02:00"[..])
        );
        assert!(
            ascii(&fields, Tag::GPSLatitudeRef).is_some(),
            "same place: kept"
        );
    }

    #[test]
    fn seconds_carry_and_nul_runs_are_refused() {
        // 0.99999999° is 3599.99996 s: rounds to a full degree, not 60 s.
        let d = dms(0.999_999_99);
        assert_eq!((d[0].num, d[1].num, d[2].num), (1, 0, 0));
        let d = dms(59.94);
        assert_eq!(
            (d[0].num, d[1].num, d[2].num, d[2].denom),
            (59, 56, 240_000, 10_000)
        );
        // Padding is not content: an all-NUL value is one empty string, and a model
        // name padded to a fixed width keeps its text.
        assert!(
            matches!(decode(2, &[0; 65_536], true), Some(Value::Ascii(v)) if v == [Vec::<u8>::new()])
        );
        let mut padded = b"Canon EOS 40D".to_vec();
        padded.resize(32, 0);
        assert!(
            matches!(decode(2, &padded, true), Some(Value::Ascii(v)) if v == [b"Canon EOS 40D".to_vec()])
        );
        // NULs inside the text still count against the limit.
        assert!(decode(2, b"a\0b\0c\0d\0e\0f\0g\0h\0i\0\0\0", true).is_none());
        assert!(
            matches!(decode(2, b"Cam\0", true), Some(Value::Ascii(v)) if v == [b"Cam".to_vec()])
        );
    }

    #[test]
    fn many_entries_sharing_one_large_value_stay_bounded() {
        // 20 000 IFD0 entries (known and unknown tags) all pointing at one 300 KB
        // value, plus a small Make: only the Make is read.
        let blob = vec![b'x'; 300_000];
        let mut ifd0 = Ifd::new().with(tag::MAKE, Val::Ascii("Cam".into()));
        for i in 0..20_000u16 {
            let number = if i % 2 == 0 {
                tag::IMAGE_DESCRIPTION
            } else {
                0x5000 + i / 2
            };
            ifd0 = ifd0.with(number, Val::Undefined(Vec::new()));
        }
        let mut tiff = TiffBuilder::default().build(&ifd0);
        let blob_at = tiff.len() as u32;
        tiff.extend_from_slice(&blob);
        // Point every UNDEFINED entry at the blob with a count of its full length.
        let ifd_at = u32::from_le_bytes(tiff[4..8].try_into().unwrap()) as usize;
        let count = usize::from(u16::from_le_bytes([tiff[ifd_at], tiff[ifd_at + 1]]));
        for i in 0..count {
            let e = ifd_at + 2 + 12 * i;
            if u16::from_le_bytes([tiff[e + 2], tiff[e + 3]]) == 7 {
                tiff[e + 4..e + 8].copy_from_slice(&(blob.len() as u32).to_le_bytes());
                tiff[e + 8..e + 12].copy_from_slice(&blob_at.to_le_bytes());
            }
        }
        let src = SourceExif::parse(&tiff).unwrap();
        assert_eq!(src.fields().len(), 1, "{:?}", src.fields().first());
        assert_eq!(src.fields()[0].tag, Tag::Make);

        // Values below the per-value cap are kept up to the total: 4 of 8.
        let known_undefined = [
            0x9286, 0xa40b, 0xa20c, 0x8828, 0xa302, 0xa300, 0xa301, 0xa000,
        ];
        let exif = known_undefined.iter().fold(Ifd::new(), |ifd, &t| {
            ifd.with(t, Val::Undefined(vec![b'c'; 60_000]))
        });
        let ifd0 = Ifd::new().with(tag::EXIF_IFD, Val::Ifds(vec![exif]));
        let src = SourceExif::parse(&TiffBuilder::default().build(&ifd0)).unwrap();
        let total: usize = src
            .fields()
            .iter()
            .map(|f| match &f.value {
                Value::Undefined(v, _) => v.len(),
                _ => 0,
            })
            .sum();
        assert!(total <= MAX_TOTAL, "{total}");
        assert_eq!(src.fields().len(), 4);
    }

    #[test]
    fn no_exif_gives_nothing() {
        assert!(SourceExif::parse(&[]).is_none());
        assert!(SourceExif::parse(b"garbage").is_none());
        let jpeg = fixtures::jpeg(&fixtures::quadrants(8, 8), 90);
        assert!(exif_block(&jpeg, MediaFormat::Jpeg).is_none());
    }
}
