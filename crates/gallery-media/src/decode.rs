//! Still-image decoding to 8-bit sRGB with caps enforced before decoding.
//!
//! * JPEG/PNG/TIFF/BMP/GIF/WebP through `image` (zune-jpeg for JPEG);
//! * RAW: an existing development file when the caller supplies one, else the largest
//!   embedded JPEG preview found by the own TIFF walker ([`crate::tiff`]);
//! * HEIC/AVIF through [`crate::heif`].
//!
//! The result holds the **stored** pixels plus the orientation to display them with;
//! [`crate::render`] applies it. Embedded ICC profiles are converted to sRGB here.

use std::io::Cursor;
use std::path::Path;

use gallery_types::media::{MediaFormat, MediaKind, Orientation};
use image::{DynamicImage, ImageDecoder, ImageFormat, RgbImage};
use serde::{Deserialize, Serialize};

use crate::color::{self, ColorOutcome};
use crate::error::{MediaError, Result};
use crate::ffmpeg::FfmpegConfig;
use crate::heif::{self, HeifBackend};
use crate::limits::Limits;
use crate::metadata::{self, Metadata};
use crate::sniff;
use crate::tiff;

/// Settings for one decode.
#[derive(Debug, Clone, Copy)]
pub struct DecodeOptions<'a> {
    /// Caps.
    pub limits: Limits,
    /// ffmpeg, for the HEIF fallback.
    pub ffmpeg: Option<&'a FfmpegConfig>,
    /// Directory for temporary files (inside the worker's output dir).
    pub scratch_dir: &'a Path,
}

/// Where the pixels came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// The file itself.
    Image,
    /// The largest JPEG preview embedded in a RAW file.
    RawPreview,
    /// A development (rendition) file supplied by the caller.
    Development,
    /// HEIF decoded by libheif.
    HeifLibheif,
    /// HEIF decoded by the ffmpeg fallback.
    HeifFfmpeg,
    /// A frame extracted from a video.
    VideoFrame,
}

/// A decoded still image.
#[derive(Debug)]
pub struct Decoded {
    /// Stored pixels, sRGB.
    pub image: RgbImage,
    /// Orientation from the file's metadata (EXIF, or HEIF `irot`/`imir`).
    pub orientation: Orientation,
    /// Origin of the pixels.
    pub source: SourceKind,
    /// What colour management did.
    pub color: ColorOutcome,
}

/// Decodes `path`, or `development` instead when given (RAW developments, edited
/// renditions). The development's own orientation is used when it records one, else
/// the master's.
pub fn decode_still(
    path: &Path,
    development: Option<&Path>,
    opts: &DecodeOptions<'_>,
) -> Result<Decoded> {
    if let Some(dev) = development {
        let (mut d, md) = decode_file(dev, opts)?;
        if md.orientation.is_none() {
            let master = metadata::read_image_metadata(path, &opts.limits).unwrap_or_default();
            d.orientation = master.orientation.unwrap_or_default();
        }
        d.source = SourceKind::Development;
        return Ok(d);
    }
    decode_file(path, opts).map(|(d, _)| d)
}

fn decode_file(path: &Path, opts: &DecodeOptions<'_>) -> Result<(Decoded, Metadata)> {
    let sniffed = sniff::sniff_path(path)?
        .ok_or_else(|| MediaError::Unsupported("unrecognised file format".into()))?;
    if sniffed.kind == MediaKind::Video {
        return Err(MediaError::Unsupported(
            "video files are rendered from a poster frame".into(),
        ));
    }
    let data = opts.limits.read_checked(path)?;
    decode_bytes(&data, sniffed.format, opts)
}

/// Decodes an in-memory still image of a known format.
pub fn decode_bytes(
    data: &[u8],
    format: MediaFormat,
    opts: &DecodeOptions<'_>,
) -> Result<(Decoded, Metadata)> {
    let limits = &opts.limits;
    let mut md = Metadata::default();
    metadata::image_metadata_from_bytes(data, format, &mut md);
    let orientation = md.orientation.unwrap_or_default();
    let (mut image, icc, source, nclx) = match format {
        MediaFormat::Raw => {
            let p = tiff::largest_preview(data).ok_or_else(|| {
                MediaError::Unsupported("RAW file without a usable embedded JPEG preview".into())
            })?;
            limits.check_pixels(u64::from(p.width), u64::from(p.height))?;
            let jpeg = data
                .get(p.range)
                .ok_or_else(|| MediaError::Decode("preview".into()))?;
            let (img, icc) = decode_raster(jpeg, Some(ImageFormat::Jpeg), limits)?;
            (img, icc, SourceKind::RawPreview, None)
        }
        MediaFormat::Heif | MediaFormat::Avif => {
            let h = heif::decode(data, limits, opts.ffmpeg, opts.scratch_dir)?;
            let src = match h.backend {
                HeifBackend::Libheif => SourceKind::HeifLibheif,
                HeifBackend::Ffmpeg => SourceKind::HeifFfmpeg,
            };
            (h.image, h.icc, src, h.nclx)
        }
        MediaFormat::Jpeg
        | MediaFormat::Png
        | MediaFormat::Tiff
        | MediaFormat::Bmp
        | MediaFormat::Gif
        | MediaFormat::Webp => {
            let fmt = match format {
                MediaFormat::Jpeg => ImageFormat::Jpeg,
                MediaFormat::Png => ImageFormat::Png,
                MediaFormat::Tiff => ImageFormat::Tiff,
                MediaFormat::Bmp => ImageFormat::Bmp,
                MediaFormat::Gif => ImageFormat::Gif,
                _ => ImageFormat::WebP,
            };
            let (img, icc) = decode_raster(data, Some(fmt), limits)?;
            (img, icc, SourceKind::Image, None)
        }
        other => {
            return Err(MediaError::Unsupported(format!(
                "cannot decode {} as a still image",
                other.as_str()
            )));
        }
    };
    let mut outcome = color::to_srgb(&mut image, icc.as_deref());
    if outcome == ColorOutcome::NoProfile && nclx.is_some_and(|n| n.primaries == 12) {
        outcome = color::convert_with(&mut image, &color::display_p3());
    }
    Ok((
        Decoded {
            image,
            orientation,
            source,
            color: outcome,
        },
        md,
    ))
}

/// Decodes a raster format with `image`, checking the pixel cap from the header first.
/// Returns 8-bit RGB (alpha composited over white) and the embedded ICC profile.
pub fn decode_raster(
    data: &[u8],
    format: Option<ImageFormat>,
    limits: &Limits,
) -> Result<(RgbImage, Option<Vec<u8>>)> {
    let err = |e: image::ImageError| match e {
        image::ImageError::Limits(l) => MediaError::Decode(format!("decoder limit: {l}")),
        image::ImageError::Unsupported(u) => MediaError::Unsupported(u.to_string()),
        other => MediaError::Decode(other.to_string()),
    };
    let mut reader = match format {
        Some(f) => image::ImageReader::with_format(Cursor::new(data), f),
        None => image::ImageReader::new(Cursor::new(data))
            .with_guessed_format()
            .map_err(|e| MediaError::Decode(e.to_string()))?,
    };
    let mut il = image::Limits::default();
    // 16-bit RGBA is the widest intermediate `image` produces.
    il.max_alloc = Some(limits.max_pixels.saturating_mul(8).saturating_add(64 << 20));
    reader.limits(il);
    let mut dec = reader.into_decoder().map_err(err)?;
    let (w, h) = dec.dimensions();
    limits.check_pixels(u64::from(w), u64::from(h))?;
    let icc = dec.icc_profile().ok().flatten();
    let img = DynamicImage::from_decoder(dec).map_err(err)?;
    Ok((flatten(img), icc))
}

/// 8-bit RGB; transparent pixels are composited over white.
fn flatten(img: DynamicImage) -> RgbImage {
    if !img.color().has_alpha() {
        return img.into_rgb8();
    }
    let rgba = img.into_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = RgbImage::new(w, h);
    for (dst, src) in out.pixels_mut().zip(rgba.pixels()) {
        let a = u32::from(src[3]);
        for c in 0..3 {
            dst[c] = ((u32::from(src[c]) * a + 255 * (255 - a) + 127) / 255) as u8;
        }
    }
    out
}
