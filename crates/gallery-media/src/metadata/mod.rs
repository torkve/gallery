//! Metadata extraction (DESIGN.md §6): EXIF (kamadak-exif, plus the own TIFF walker
//! for RAW headers it does not accept), XMP (quick-xml) and, for video, ffprobe.
//!
//! Extraction is best-effort: unknown, missing or garbled fields become `None`; only
//! an unreadable file is an error.

mod exif;
pub mod exif_out;
mod xmp;

use std::path::Path;

use gallery_types::GeoPoint;
use gallery_types::media::{MediaFormat, MediaKind, Orientation, Rating};
use gallery_types::time::{LocalDateTime, Timestamp};
use serde::{Deserialize, Serialize};

use crate::error::{MediaError, Result};
use crate::limits::Limits;
use crate::sniff::{self, Sniffed};
use crate::{isobmff, jpeg, tiff};

pub use self::exif::parse_exif_datetime;
pub(crate) use self::exif::{capture_time as exif_capture_time, parse_offset as exif_parse_offset};
pub use self::xmp::{Xmp, parse_xmp};

/// Capture time as recorded by the source.
///
/// * EXIF gives a wall-clock `local` time, and `offset_min` when the camera wrote
///   `OffsetTimeOriginal`; `utc` is then computed.
/// * QuickTime/MP4 `creation_time` is an instant: `utc` is set, `local` and
///   `offset_min` only when the Apple `creationdate` tag carries them.
///
/// Converting a wall-clock time without offset to an instant needs the library's
/// configured zone and is left to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureTime {
    /// Wall-clock time at the place of capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<LocalDateTime>,
    /// UTC offset in minutes, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_min: Option<i16>,
    /// The instant, when it can be derived without guessing a zone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utc: Option<Timestamp>,
}

/// Video stream facts (from ffprobe).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct VideoInfo {
    /// Duration in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_s: Option<f64>,
    /// ffprobe `format_name` (e.g. `mov,mp4,m4a,3gp,3g2,mj2`, `mpegts`, `avi`).
    pub container: String,
    /// Major brand of MP4/QuickTime files (`isom`, `qt  `, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub major_brand: Option<String>,
    /// Video codec (`h264`, `hevc`, `mpeg4`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    /// Video pixel format (`yuv420p`, `yuv420p10le`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pix_fmt: Option<String>,
    /// Video codec profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Audio codec (`aac`, `mp3`, `ac3`, `pcm_s16le`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    /// Average frame rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_rate: Option<f64>,
    /// Overall bit rate in bits/s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bit_rate: Option<u64>,
    /// Whether the stream is interlaced (`field_order` not progressive).
    #[serde(default)]
    pub interlaced: bool,
}

/// Everything extracted from one file. Dimensions are those of the **stored**
/// (unrotated) pixels; `orientation` says how to display them.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Metadata {
    /// Detected format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<MediaFormat>,
    /// Photo or video.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<MediaKind>,
    /// Stored width in pixels (for RAW: the sensor output size when recorded, else the
    /// largest preview).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Stored height in pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Display orientation of the stored pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orientation: Option<Orientation>,
    /// Capture time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken: Option<CaptureTime>,
    /// Position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gps: Option<GeoPoint>,
    /// Camera make.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_make: Option<String>,
    /// Camera model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_model: Option<String>,
    /// Lens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens: Option<String>,
    /// ISO sensitivity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso: Option<u32>,
    /// f-number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aperture: Option<f64>,
    /// Exposure time in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutter_s: Option<f64>,
    /// Focal length in millimetres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focal_mm: Option<f64>,
    /// Title (XMP `dc:title`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Caption (XMP `dc:description`, else a meaningful EXIF `ImageDescription`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    /// Keywords (XMP `dc:subject`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
    /// Hierarchical keywords (XMP `lr:hierarchicalSubject`, `digiKam:TagsList`),
    /// segments separated by `|`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hierarchical_keywords: Vec<String>,
    /// Rating (XMP `xmp:Rating`, else EXIF 0x4746).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<Rating>,
    /// Video facts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<VideoInfo>,
    /// Apple content identifier, shared by the still and the movie of one Live Photo
    /// (the still's Apple maker note tag 0x0011; the movie's QuickTime
    /// `com.apple.quicktime.content.identifier`). See [`content_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_id: Option<String>,
}

/// A content identifier as stored: 1–64 ASCII letters, digits and `-` (Apple writes an
/// upper-case UUID); anything else is dropped.
pub fn content_id(raw: &str) -> Option<String> {
    let s = raw.trim_end_matches('\0').trim();
    (!s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .then(|| s.to_ascii_uppercase())
}

impl Metadata {
    /// Fills every field that is `None` here from `other`.
    pub(crate) fn fill_from(&mut self, other: Metadata) {
        macro_rules! fill {
            ($($f:ident),*) => { $( if self.$f.is_none() { self.$f = other.$f; } )* };
        }
        fill!(
            format,
            kind,
            width,
            height,
            orientation,
            taken,
            gps,
            camera_make,
            camera_model,
            lens,
            iso,
            aperture,
            shutter_s,
            focal_mm,
            title,
            caption,
            rating,
            video,
            content_id
        );
        if self.keywords.is_empty() {
            self.keywords = other.keywords;
        }
        if self.hierarchical_keywords.is_empty() {
            self.hierarchical_keywords = other.hierarchical_keywords;
        }
    }

    /// Display dimensions (orientation applied).
    pub fn display_dimensions(&self) -> Option<(u32, u32)> {
        let (w, h) = (self.width?, self.height?);
        Some(
            if self.orientation.is_some_and(Orientation::swaps_dimensions) {
                (h, w)
            } else {
                (w, h)
            },
        )
    }
}

/// Reads still-image metadata. Video files get only their format here; their
/// metadata comes from [`crate::video::probe`] (which needs ffprobe).
pub fn read_image_metadata(path: &Path, limits: &Limits) -> Result<Metadata> {
    let sniffed = sniff::sniff_path(path)?;
    let Some(Sniffed { format, kind }) = sniffed else {
        return Err(MediaError::Unsupported("unrecognised file format".into()));
    };
    let mut md = Metadata {
        format: Some(format),
        kind: Some(kind),
        ..Metadata::default()
    };
    if kind == MediaKind::Video || format == MediaFormat::Xmp || format == MediaFormat::Aae {
        return Ok(md);
    }
    let data = limits.read_checked(path)?;
    image_metadata_from_bytes(&data, format, &mut md);
    Ok(md)
}

/// Fills `md` from an in-memory still image of a known format. Never fails.
pub fn image_metadata_from_bytes(data: &[u8], format: MediaFormat, md: &mut Metadata) {
    let mut xmp_bytes: Option<&[u8]> = None;
    let mut owned_xmp: Option<Vec<u8>> = None;
    match format {
        MediaFormat::Jpeg => {
            if let Some(info) = jpeg::scan(data) {
                if let Some(r) = info.exif.clone()
                    && let Some(tiff) = data.get(r)
                {
                    md.fill_from(exif::from_tiff(tiff.to_vec()));
                }
                xmp_bytes = info.xmp.and_then(|r| data.get(r));
                if let Some(f) = info.frame {
                    md.width = Some(u32::from(f.width));
                    md.height = Some(u32::from(f.height));
                }
            }
        }
        MediaFormat::Raw => raw_metadata(data, md),
        MediaFormat::Tiff => {
            if let Some(t) = tiff::Tiff::parse(data) {
                owned_xmp = t.xmp().map(<[u8]>::to_vec);
                if let Some((w, h)) = t.ifd0_dimensions() {
                    md.width = Some(w);
                    md.height = Some(h);
                }
            }
            md.fill_from(exif::from_tiff(data.to_vec()));
        }
        MediaFormat::Heif | MediaFormat::Avif => {
            if let Some(h) = isobmff::parse(data) {
                // Stored size = the decoded pixels after the clean-aperture crop.
                let (w, hh) = h.crop.map_or((h.width, h.height), |c| (c.width, c.height));
                md.width = Some(w);
                md.height = Some(hh);
                // irot/imir are mandatory in HEIF and supersede EXIF orientation.
                md.orientation = Some(heif_orientation(&h.transforms));
                if let Some(e) = h.exif {
                    md.fill_from(exif::from_tiff(e));
                }
                owned_xmp = h.xmp;
            }
        }
        MediaFormat::Png | MediaFormat::Webp | MediaFormat::Gif | MediaFormat::Bmp => {
            container_metadata(data, md);
            owned_xmp = find_xmp_packet(data).map(<[u8]>::to_vec);
        }
        _ => {}
    }
    if let Some(x) = xmp_bytes.or(owned_xmp.as_deref())
        && let Ok(text) = std::str::from_utf8(trim_nul(x))
    {
        apply_xmp(md, parse_xmp(text));
    }
}

fn trim_nul(b: &[u8]) -> &[u8] {
    let end = b.iter().rposition(|&c| c != 0).map_or(0, |p| p + 1);
    &b[..end]
}

fn apply_xmp(md: &mut Metadata, x: Xmp) {
    // XMP curation fields win over EXIF ImageDescription.
    if x.title.is_some() {
        md.title = x.title;
    }
    if x.description.is_some() {
        md.caption = x.description;
    }
    if !x.keywords.is_empty() {
        md.keywords = x.keywords;
    }
    if !x.hierarchical_keywords.is_empty() {
        md.hierarchical_keywords = x.hierarchical_keywords;
    }
    if x.rating.is_some() {
        md.rating = x.rating;
    }
    if md.taken.is_none() {
        md.taken = x.created;
    }
}

fn container_metadata(data: &[u8], md: &mut Metadata) {
    let cursor = std::io::Cursor::new(data);
    let Ok(reader) = image::ImageReader::new(cursor).with_guessed_format() else {
        return;
    };
    let Ok(mut dec) = reader.into_decoder() else {
        return;
    };
    use image::ImageDecoder;
    let (w, h) = dec.dimensions();
    md.width = Some(w);
    md.height = Some(h);
    if let Ok(Some(exif)) = dec.exif_metadata() {
        let tiff = exif
            .strip_prefix(b"Exif\0\0")
            .map_or(exif.clone(), <[u8]>::to_vec);
        md.fill_from(exif::from_tiff(tiff));
    }
}

fn raw_metadata(data: &[u8], md: &mut Metadata) {
    if data.starts_with(b"FUJIFILMCCD-RAW") {
        if let Some(t) = tiff::raf_exif(data) {
            md.fill_from(exif::from_tiff(t.to_vec()));
        }
    } else if let Some(t) = tiff::Tiff::parse(data) {
        let mut exif_md = exif::from_tiff(t.normalized());
        // Some RAWs keep the full EXIF only inside the embedded JPEG.
        if exif_md.taken.is_none()
            && let Some(p) = tiff::largest_preview(data)
            && let Some(j) = data.get(p.range.clone())
            && let Some(info) = jpeg::scan(j)
            && let Some(e) = info.exif.and_then(|r| j.get(r))
        {
            exif_md.fill_from(exif::from_tiff(e.to_vec()));
        }
        md.fill_from(exif_md);
        if let Some(x) = t.xmp()
            && let Ok(text) = std::str::from_utf8(trim_nul(x))
        {
            apply_xmp(md, parse_xmp(text));
        }
    }
    if md.width.is_none()
        && let Some(p) = tiff::largest_preview(data)
    {
        md.width = Some(p.width);
        md.height = Some(p.height);
    }
}

/// Display orientation equivalent to HEIF transformations applied in order.
pub fn heif_orientation(transforms: &[isobmff::Transform]) -> Orientation {
    let mut o = Orientation::TopLeft;
    for t in transforms {
        match *t {
            isobmff::Transform::Rotate(ccw) => {
                for _ in 0..ccw {
                    o = o.rotate_ccw();
                }
            }
            isobmff::Transform::Mirror(false) => o = o.flip_horizontal(),
            isobmff::Transform::Mirror(true) => o = o.flip_vertical(),
        }
    }
    o
}

/// Finds an XMP packet anywhere in `data` (WebP/PNG/GIF keep it in chunks that are
/// cheaper to scan for than to parse).
pub fn find_xmp_packet(data: &[u8]) -> Option<&[u8]> {
    let start = memchr::memmem::find(data, b"<x:xmpmeta")?;
    let end_tag = b"</x:xmpmeta>";
    let rel_end = memchr::memmem::find(&data[start..], end_tag)?;
    data.get(start..start + rel_end + end_tag.len())
}
