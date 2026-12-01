//! Derivatives (DESIGN.md §6): JPEG thumbnails 256/512, preview 2048 and face crops,
//! and full renders (JPEG, PNG, TIFF or BMP) for downloads and exports, produced from
//! one decode + render.

use std::borrow::Cow;
use std::fs::File;
use std::io::{BufWriter, Seek, Write};
use std::path::{Path, PathBuf};

use gallery_types::edits::Edits;
use gallery_types::faces::FaceBox;
use gallery_types::media::MediaFormat;
use image::{ImageEncoder, RgbImage};
use serde::{Deserialize, Serialize};

use crate::decode::{self, DecodeOptions, SourceKind};
use crate::error::{MediaError, Result};
use crate::metadata::exif_out::{self, ExifFacts, SourceExif};
use crate::render::{self, ColorTransform, Prepared, RenderOptions};
use crate::resize;
use crate::sniff;

/// File format of a [`Variant::Full`] render.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputFormat {
    /// Baseline JPEG.
    #[default]
    Jpeg,
    /// PNG, 8-bit RGB.
    Png,
    /// Uncompressed TIFF, 8-bit RGB.
    Tiff,
    /// 24-bit BMP.
    Bmp,
}

impl OutputFormat {
    /// File name extension.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::Tiff => "tif",
            Self::Bmp => "bmp",
        }
    }

    /// Media type.
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
            Self::Tiff => "image/tiff",
            Self::Bmp => "image/bmp",
        }
    }

    /// Whether renders in this format carry the source's EXIF when asked to (JPEG APP1,
    /// PNG `eXIf`).
    pub fn carries_exif(self) -> bool {
        matches!(self, Self::Jpeg | Self::Png)
    }

    fn is_jpeg(&self) -> bool {
        *self == Self::Jpeg
    }

    fn name(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Png => "png",
            Self::Tiff => "tiff",
            Self::Bmp => "bmp",
        }
    }
}

/// One derivative kind.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Variant {
    /// Thumbnail, longest edge 256.
    Thumb256,
    /// Thumbnail, longest edge 512.
    Thumb512,
    /// Preview, longest edge 2048.
    Preview2048,
    /// A rectangle of the oriented, uncropped image (DESIGN.md §4.2 face geometry),
    /// scaled down so its longest edge is at most `size` (never up).
    FaceCrop {
        /// Normalised rectangle.
        rect: FaceBox,
        /// Longest edge.
        size: u32,
    },
    /// Full-resolution render (downloads, exports of the edited version); a
    /// straightened window larger than the source comes out at the source's pixel
    /// count ([`crate::render::render`]). The bounds apply together, as a box, and
    /// never upscale.
    Full {
        /// Longest edge; `None` keeps the rendered size.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_edge: Option<u32>,
        /// Width limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_width: Option<u32>,
        /// Height limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_height: Option<u32>,
        /// JPEG quality 1…100 (ignored by the other formats).
        quality: u8,
        /// File format.
        #[serde(default, skip_serializing_if = "OutputFormat::is_jpeg")]
        format: OutputFormat,
        /// Copy the source's EXIF into the output, with the library's capture time
        /// and location ([`crate::metadata::exif_out`]; JPEG and PNG only); `None`
        /// writes no metadata.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exif: Option<ExifFacts>,
    },
    /// Raw pixels of the oriented, uncropped image (like [`Variant::FaceCrop`], no
    /// other edits), longest edge at most `max_edge` (never up): `width · height · 3`
    /// bytes of RGB, rows top to bottom, no header (the size is in [`OutputInfo`]).
    /// For in-server analysis (face detection) of pixels decoded by the worker; not
    /// cached.
    Rgb {
        /// Longest edge.
        max_edge: u32,
    },
}

impl Variant {
    /// A JPEG [`Variant::Full`] bounded by `max_edge` only, without metadata.
    pub fn full_jpeg(max_edge: Option<u32>, quality: u8) -> Self {
        Self::Full {
            max_edge,
            max_width: None,
            max_height: None,
            quality,
            format: OutputFormat::Jpeg,
            exif: None,
        }
    }

    /// Upper bound of the output's longest edge (`u32::MAX` when a [`Variant::Full`]
    /// bounds at most one side: its long edge is known only after crop and
    /// orientation).
    pub fn max_edge(&self) -> u32 {
        match self {
            Self::Thumb256 => 256,
            Self::Thumb512 => 512,
            Self::Preview2048 => 2048,
            Self::FaceCrop { size, .. } => (*size).clamp(1, 4096),
            Self::Full { .. } => {
                let (w, h) = self.bounds();
                w.max(h)
            }
            Self::Rgb { max_edge } => (*max_edge).clamp(1, 8192),
        }
    }

    /// The box (width, height) the output is fitted into; `u32::MAX` is unbounded.
    pub fn bounds(&self) -> (u32, u32) {
        match self {
            Self::Full {
                max_edge,
                max_width,
                max_height,
                ..
            } => {
                let edge = max_edge.map_or(u32::MAX, |m| m.max(1));
                let side = |b: &Option<u32>| b.map_or(u32::MAX, |m| m.max(1)).min(edge);
                (side(max_width), side(max_height))
            }
            v => (v.max_edge(), v.max_edge()),
        }
    }

    /// Whether the output gets the source's EXIF.
    pub fn wants_exif(&self) -> bool {
        matches!(self, Self::Full { format, exif: Some(_), .. } if format.carries_exif())
    }

    /// JPEG quality.
    pub fn quality(&self) -> u8 {
        match self {
            Self::Thumb256 | Self::Thumb512 => 82,
            Self::Preview2048 => 85,
            Self::FaceCrop { .. } => 90,
            Self::Full { quality, .. } => (*quality).clamp(1, 100),
            Self::Rgb { .. } => 100,
        }
    }

    /// Stable name used in cache keys.
    pub fn cache_name(&self) -> String {
        match self {
            Self::Thumb256 => "thumb256".into(),
            Self::Thumb512 => "thumb512".into(),
            Self::Preview2048 => "preview2048".into(),
            // Exact bit patterns: distinct rectangles never share a cache entry.
            Self::FaceCrop { rect, size } => format!(
                "face-{:08x}{:08x}{:08x}{:08x}-{size}",
                rect.x.to_bits(),
                rect.y.to_bits(),
                rect.w.to_bits(),
                rect.h.to_bits()
            ),
            Self::Full {
                max_edge,
                max_width,
                max_height,
                quality,
                format,
                ..
            } => {
                let mut n = String::from("full");
                if let Some(m) = max_edge {
                    n.push_str(&format!("-{m}"));
                }
                if let Some(w) = max_width {
                    n.push_str(&format!("-w{w}"));
                }
                if let Some(h) = max_height {
                    n.push_str(&format!("-h{h}"));
                }
                match format {
                    OutputFormat::Jpeg => n.push_str(&format!("-q{}", (*quality).clamp(1, 100))),
                    f => {
                        n.push('-');
                        n.push_str(f.name());
                    }
                }
                if let Self::Full {
                    exif: Some(facts), ..
                } = self
                    && self.wants_exif()
                {
                    n.push_str(&format!("-exif{:016x}", facts.digest()));
                }
                n
            }
            Self::Rgb { max_edge } => format!("rgb-{}", (*max_edge).clamp(1, 8192)),
        }
    }
}

/// Where one derivative goes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputSpec {
    /// What to produce.
    pub variant: Variant,
    /// File to create (must not exist; must lie in the worker's output dir).
    pub path: PathBuf,
}

/// A produced derivative.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputInfo {
    /// What was produced.
    pub variant: Variant,
    /// Where.
    pub path: PathBuf,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// File size.
    pub bytes: u64,
}

/// Result of [`render_derivatives`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenderReport {
    /// Produced files, in request order.
    pub outputs: Vec<OutputInfo>,
    /// Origin of the pixels.
    pub source: SourceKind,
    /// Displayed size of the edited image at the decoded resolution (oriented, after
    /// straighten and crop).
    pub width: u32,
    /// See `width`.
    pub height: u32,
}

/// Decodes `input` (or `development`), renders `edits` and writes every output.
///
/// The geometry is rendered once (from a downscaled source when every output is much
/// smaller than the edited image); each output is then resized and gets the colour
/// adjustments last, as in Shotwell. Face crops are cut from the oriented but otherwise
/// unedited image (face geometry ignores crop and straighten).
pub fn render_derivatives(
    input: &Path,
    development: Option<&Path>,
    edits: Option<&Edits>,
    outputs: &[OutputSpec],
    opts: &DecodeOptions<'_>,
) -> Result<RenderReport> {
    // The EXIF of the file whose pixels are delivered (a development or version),
    // else the master's; a RAW master's own EXIF comes first.
    let exif = if outputs.iter().any(|o| o.variant.wants_exif()) {
        let read = |p: &Path| exif_out::read_source_exif(p, &opts.limits);
        let raw_master = sniff::sniff_path(input)
            .ok()
            .flatten()
            .is_some_and(|s| s.format == MediaFormat::Raw);
        match development {
            Some(dev) if !raw_master => read(dev).or_else(|| read(input)),
            _ => read(input).or_else(|| development.and_then(read)),
        }
    } else {
        None
    };
    let decoded = decode::decode_still(input, development, opts)?;
    let source = decoded.source;
    let is_face =
        |o: &&OutputSpec| matches!(o.variant, Variant::FaceCrop { .. } | Variant::Rgb { .. });
    let max_output_edge = outputs
        .iter()
        .filter(|o| !is_face(o))
        .map(|o| o.variant.max_edge())
        .max();
    let render_opts = RenderOptions {
        max_output_edge,
        // Without edited outputs the render is orientation-only (below) and already
        // is the unedited image.
        keep_unedited: max_output_edge.is_some() && outputs.iter().any(|o| is_face(&o)),
    };
    // Face crops alone need only the orientation; the full document is still
    // validated and gives the reported size.
    let orientation_only;
    let mut edited_size = None;
    let edits = match (edits, max_output_edge) {
        (Some(e), None) => {
            edited_size = Some(render::edited_size(
                decoded.image.dimensions(),
                decoded.orientation,
                e,
            )?);
            orientation_only = Edits {
                orientation: e.orientation,
                ..Edits::default()
            };
            Some(&orientation_only)
        }
        (e, _) => e,
    };
    let prepared = render::prepare(decoded, edits, render_opts)?;
    let (width, height) = edited_size.unwrap_or(prepared.full_size);
    let outputs = write_prepared_with(prepared, outputs, exif.as_ref())?;
    Ok(RenderReport {
        outputs,
        source,
        width,
        height,
    })
}

/// Writes each requested variant of a display-ready image. On failure the files this
/// call created are removed again.
pub fn write_variants(img: &RgbImage, outputs: &[OutputSpec]) -> Result<Vec<OutputInfo>> {
    write_outputs(Cow::Borrowed(img), None, None, outputs, None)
}

/// Writes each requested variant of a [`Prepared`] render: resize, then the colour
/// adjustments; face crops from [`Prepared::unedited`]. A full-size output is written
/// from the prepared buffer itself (adjusted in place when it is the last one to read
/// it), not from a copy.
pub fn write_prepared(p: Prepared, outputs: &[OutputSpec]) -> Result<Vec<OutputInfo>> {
    write_prepared_with(p, outputs, None)
}

/// [`write_prepared`], copying `exif` into the outputs that ask for it
/// ([`Variant::wants_exif`]).
pub fn write_prepared_with(
    p: Prepared,
    outputs: &[OutputSpec],
    exif: Option<&SourceExif>,
) -> Result<Vec<OutputInfo>> {
    let Prepared {
        image,
        color,
        unedited,
        ..
    } = p;
    write_outputs(
        Cow::Owned(image),
        unedited.as_ref(),
        color.as_ref(),
        outputs,
        exif,
    )
}

/// `img` resized to fit the `(width, height)` box, borrowed when it already fits.
fn fitted(img: &RgbImage, (max_w, max_h): (u32, u32)) -> Result<Cow<'_, RgbImage>> {
    let (w, h) = img.dimensions();
    let (nw, nh) = resize::fit_box(w, h, max_w, max_h);
    if (nw, nh) == (w, h) {
        Ok(Cow::Borrowed(img))
    } else {
        resize::resize_exact(img, nw, nh).map(Cow::Owned)
    }
}

fn write_outputs(
    main: Cow<'_, RgbImage>,
    unedited: Option<&RgbImage>,
    color: Option<&ColorTransform>,
    outputs: &[OutputSpec],
    exif: Option<&SourceExif>,
) -> Result<Vec<OutputInfo>> {
    let reads_main = |v: &Variant| match v {
        Variant::FaceCrop { .. } | Variant::Rgb { .. } => unedited.is_none(),
        _ => true,
    };
    let last_main = outputs.iter().rposition(|o| reads_main(&o.variant));
    let mut main = Some(main);
    let mut done: Vec<OutputInfo> = Vec::with_capacity(outputs.len());
    let result = (|| {
        for (i, spec) in outputs.iter().enumerate() {
            // `main` is only taken after the last variant that reads it.
            let consumed = || MediaError::Encode("prepared image already consumed".into());
            let scaled: Cow<'_, RgbImage> = match spec.variant {
                Variant::FaceCrop { rect, .. } => {
                    let faces = match unedited {
                        Some(u) => u,
                        None => main.as_deref().ok_or_else(consumed)?,
                    };
                    let crop = face_crop(faces, rect)?;
                    Cow::Owned(resize::resize_to_fit(&crop, spec.variant.max_edge())?)
                }
                Variant::Rgb { .. } => {
                    let faces = match unedited {
                        Some(u) => u,
                        None => main.as_deref().ok_or_else(consumed)?,
                    };
                    fitted(faces, spec.variant.bounds())?
                }
                v => match (
                    fitted(main.as_deref().ok_or_else(consumed)?, v.bounds())?,
                    color,
                ) {
                    (s, None) => s,
                    (Cow::Owned(mut s), Some(c)) => {
                        c.apply(&mut s);
                        Cow::Owned(s)
                    }
                    (Cow::Borrowed(_), Some(c)) => {
                        // Full size: adjust the buffer itself when nothing reads it later.
                        let mut s = if Some(i) == last_main {
                            main.take().ok_or_else(consumed)?.into_owned()
                        } else {
                            main.as_deref().ok_or_else(consumed)?.clone()
                        };
                        c.apply(&mut s);
                        Cow::Owned(s)
                    }
                },
            };
            let bytes = match spec.variant {
                Variant::Rgb { .. } => write_raw_new(&spec.path, &scaled)?,
                Variant::Full {
                    format,
                    exif: facts,
                    ..
                } => {
                    let block = exif
                        .zip(facts)
                        .filter(|_| spec.variant.wants_exif())
                        .and_then(|(e, f)| e.for_output(scaled.width(), scaled.height(), &f));
                    write_image_new(&spec.path, &scaled, format, spec.variant.quality(), block)?
                }
                _ => write_jpeg_new(&spec.path, &scaled, spec.variant.quality())?,
            };
            done.push(OutputInfo {
                variant: spec.variant,
                path: spec.path.clone(),
                width: scaled.width(),
                height: scaled.height(),
                bytes,
            });
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(done),
        Err(e) => {
            for o in &done {
                let _ = std::fs::remove_file(&o.path);
            }
            Err(e)
        }
    }
}

/// Cuts a normalised rectangle out of `img` (at least one pixel).
pub fn face_crop(img: &RgbImage, rect: FaceBox) -> Result<RgbImage> {
    rect.validate()
        .map_err(|e| MediaError::Invalid(format!("face rectangle: {e}")))?;
    let (w, h) = img.dimensions();
    let px = |f: f32, total: u32| ((f64::from(f) * f64::from(total)).round() as u32).min(total);
    let x0 = px(rect.x, w).min(w.saturating_sub(1));
    let y0 = px(rect.y, h).min(h.saturating_sub(1));
    let x1 = px(rect.x + rect.w, w).clamp(x0 + 1, w);
    let y1 = px(rect.y + rect.h, h).clamp(y0 + 1, h);
    Ok(image::imageops::crop_imm(img, x0, y0, x1 - x0, y1 - y0).to_image())
}

/// Creates `path` (failing if it exists) and writes the raw RGB bytes of `img`
/// ([`Variant::Rgb`]); returns its size.
pub fn write_raw_new(path: &Path, img: &RgbImage) -> Result<u64> {
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| MediaError::io(path, e))?;
    file.write_all(img.as_raw())
        .map_err(|e| MediaError::io(path, e))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(path);
        })?;
    Ok(img.as_raw().len() as u64)
}

/// A [`Variant::Rgb`] output of `width × height` pixels from its bytes: exactly
/// `width · height · 3` of them, and neither side may exceed `max_edge`.
pub fn raw_image(data: Vec<u8>, width: u32, height: u32, max_edge: u32) -> Result<RgbImage> {
    let expected = raw_len(width, height, max_edge)?;
    if data.len() as u64 != expected {
        return Err(MediaError::Invalid(format!(
            "raw output has {} bytes, expected {expected}",
            data.len()
        )));
    }
    RgbImage::from_raw(width, height, data)
        .ok_or_else(|| MediaError::Invalid("raw output size mismatch".into()))
}

/// Byte length of a `width`×`height` RGB raw output, refused beyond `max_edge`.
pub fn raw_len(width: u32, height: u32, max_edge: u32) -> Result<u64> {
    if width == 0 || height == 0 || width > max_edge || height > max_edge {
        return Err(MediaError::Invalid(format!(
            "raw output {width}×{height} exceeds {max_edge}"
        )));
    }
    Ok(u64::from(width) * u64::from(height) * 3)
}

/// Creates `path` (failing if it exists) and writes `img` as JPEG; returns its size.
pub fn write_jpeg_new(path: &Path, img: &RgbImage, quality: u8) -> Result<u64> {
    write_image_new(path, img, OutputFormat::Jpeg, quality, None)
}

/// Encodes `img` in `format` into `out`; `exif` (a TIFF-structured block) goes into a
/// JPEG APP1 segment or a PNG `eXIf` chunk and is ignored by the other formats. A
/// block too large for a JPEG segment is left out.
pub fn encode_image<W: Write + Seek>(
    img: &RgbImage,
    format: OutputFormat,
    quality: u8,
    exif: Option<Vec<u8>>,
    out: W,
) -> Result<()> {
    let (w, h) = img.dimensions();
    let rgb = image::ExtendedColorType::Rgb8;
    let encode = |e: image::ImageError| MediaError::Encode(format!("{}: {e}", format.name()));
    let unsupported = |e: image::error::UnsupportedError| {
        MediaError::Encode(format!("{} metadata: {e}", format.name()))
    };
    match format {
        OutputFormat::Jpeg => {
            let mut enc =
                image::codecs::jpeg::JpegEncoder::new_with_quality(out, quality.clamp(1, 100));
            if let Some(block) = exif.filter(|b| b.len() <= exif_out::MAX_JPEG_EXIF) {
                enc.set_exif_metadata(block).map_err(unsupported)?;
            }
            enc.write_image(img.as_raw(), w, h, rgb).map_err(encode)
        }
        OutputFormat::Png => {
            let mut enc = image::codecs::png::PngEncoder::new(out);
            if let Some(block) = exif {
                enc.set_exif_metadata(block).map_err(unsupported)?;
            }
            enc.write_image(img.as_raw(), w, h, rgb).map_err(encode)
        }
        OutputFormat::Tiff => image::codecs::tiff::TiffEncoder::new(out)
            .write_image(img.as_raw(), w, h, rgb)
            .map_err(encode),
        OutputFormat::Bmp => {
            let mut out = out;
            image::codecs::bmp::BmpEncoder::new(&mut out)
                .write_image(img.as_raw(), w, h, rgb)
                .map_err(encode)
        }
    }
}

/// Creates `path` (failing if it exists) and writes `img` in `format` (see
/// [`encode_image`]); returns its size.
pub fn write_image_new(
    path: &Path,
    img: &RgbImage,
    format: OutputFormat,
    quality: u8,
    exif: Option<Vec<u8>>,
) -> Result<u64> {
    let file = File::options()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| MediaError::io(path, e))?;
    let write = || -> Result<u64> {
        let mut w = BufWriter::new(file);
        encode_image(img, format, quality, exif, &mut w)?;
        w.flush().map_err(|e| MediaError::io(path, e))?;
        let file = w
            .into_inner()
            .map_err(|e| MediaError::io(path, e.into_error()))?;
        Ok(file.metadata().map_err(|e| MediaError::io(path, e))?.len())
    };
    write().inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn face_crop_cache_names_are_exact() {
        let a = Variant::FaceCrop {
            rect: FaceBox {
                x: 0.1,
                y: 0.2,
                w: 0.3,
                h: 0.4,
            },
            size: 256,
        };
        let b = Variant::FaceCrop {
            rect: FaceBox {
                x: 0.1 + 1e-7,
                y: 0.2,
                w: 0.3,
                h: 0.4,
            },
            size: 256,
        };
        assert_ne!(a.cache_name(), b.cache_name());
        assert_eq!(a.cache_name(), a.cache_name());
    }

    fn full(
        edge: Option<u32>,
        w: Option<u32>,
        h: Option<u32>,
        format: OutputFormat,
        exif: bool,
    ) -> Variant {
        Variant::Full {
            max_edge: edge,
            max_width: w,
            max_height: h,
            quality: 90,
            format,
            exif: exif.then(ExifFacts::default),
        }
    }

    #[test]
    fn full_cache_names_cover_format_bounds_and_exif() {
        use OutputFormat::{Bmp, Jpeg, Png, Tiff};
        // The plain JPEG names are unchanged, and so is the wire form.
        assert_eq!(
            Variant::full_jpeg(Some(2048), 90).cache_name(),
            "full-2048-q90"
        );
        assert_eq!(Variant::full_jpeg(None, 85).cache_name(), "full-q85");
        assert_eq!(
            serde_json::to_value(Variant::full_jpeg(Some(100), 90)).unwrap(),
            serde_json::json!({"kind": "full", "max_edge": 100, "quality": 90})
        );
        let variants = [
            full(None, None, None, Jpeg, false),
            full(None, None, None, Jpeg, true),
            full(None, None, None, Png, false),
            full(None, None, None, Png, true),
            full(None, None, None, Tiff, false),
            full(None, None, None, Bmp, false),
            full(Some(800), None, None, Jpeg, false),
            full(None, Some(800), None, Jpeg, false),
            full(None, None, Some(800), Jpeg, false),
            full(None, Some(800), Some(600), Jpeg, false),
            full(Some(800), Some(600), None, Png, false),
        ];
        let names: std::collections::HashSet<String> =
            variants.iter().map(Variant::cache_name).collect();
        assert_eq!(names.len(), variants.len(), "{names:?}");
        assert!(
            names
                .iter()
                .all(|n| n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        );
        // Quality does not apply to the lossless formats, EXIF not to TIFF/BMP.
        let png = |quality: u8| Variant::Full {
            max_edge: None,
            max_width: None,
            max_height: None,
            quality,
            format: Png,
            exif: None,
        };
        assert_eq!(png(50).cache_name(), png(90).cache_name());
        assert_eq!(
            full(None, None, None, Tiff, true).cache_name(),
            full(None, None, None, Tiff, false).cache_name()
        );
        assert!(!full(None, None, None, Bmp, true).wants_exif());
        // Different library facts never share a file.
        let with = |facts: ExifFacts| {
            Variant::Full {
                max_edge: None,
                max_width: None,
                max_height: None,
                quality: 90,
                format: Jpeg,
                exif: Some(facts),
            }
            .cache_name()
        };
        let moved = ExifFacts {
            location: Some(gallery_types::GeoPoint {
                lat: 1.0,
                lon: 2.0,
                alt: None,
            }),
            ..ExifFacts::default()
        };
        assert_ne!(with(ExifFacts::default()), with(moved));
    }

    #[test]
    fn full_bounds_form_a_box() {
        const U: u32 = u32::MAX;
        let v = |e, w, h| full(e, w, h, OutputFormat::Jpeg, false);
        assert_eq!(v(None, None, None).bounds(), (U, U));
        assert_eq!(v(None, None, None).max_edge(), U);
        assert_eq!(v(Some(1000), None, None).bounds(), (1000, 1000));
        assert_eq!(v(Some(1000), None, None).max_edge(), 1000);
        // One side alone cannot bound the long edge before crop and orientation.
        assert_eq!(v(None, Some(800), None).bounds(), (800, U));
        assert_eq!(v(None, Some(800), None).max_edge(), U);
        assert_eq!(v(None, Some(800), Some(600)).max_edge(), 800);
        assert_eq!(v(Some(500), Some(800), None).bounds(), (500, 500));
        assert_eq!(v(Some(1000), Some(800), None).bounds(), (800, 1000));
        assert_eq!(v(Some(1000), Some(800), None).max_edge(), 1000);
        assert_eq!(Variant::Thumb256.bounds(), (256, 256));
    }
}
