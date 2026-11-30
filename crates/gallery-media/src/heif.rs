//! HEIC/HEIF/AVIF decoding.
//!
//! 1. libheif (feature `heif`, built from the vendored source). Whether it can decode
//!    depends on the codec libraries found when it was built: libheif's HEVC decoder
//!    is libde265, its AV1 decoders are dav1d/libaom. Without them libheif still parses
//!    the file but refuses to decode.
//! 2. Fallback (DESIGN.md §6): the item data is extracted with the own ISOBMFF reader
//!    ([`crate::isobmff`]) and decoded by ffmpeg's HEVC / AV1 decoder, tile by tile;
//!    tiles are then assembled and cropped to the grid's output size.
//!
//! Both paths return the **stored** (unrotated, unmirrored) pixels, cropped to the
//! clean aperture (`clap`) when the file has one: `irot`/`imir` are reported as an
//! [`Orientation`](gallery_types::media::Orientation) by the metadata reader and
//! applied by the renderer like any EXIF orientation.

use std::io::Write;
use std::path::Path;

use image::RgbImage;

use crate::error::{MediaError, Result};
use crate::ffmpeg::{self, FfmpegConfig};
use crate::isobmff::{self, Codec, HeifImage, Layout, Nclx};
use crate::limits::Limits;

/// Most tiles accepted in a grid image.
const MAX_TILES: u32 = 1024;

/// Which implementation decoded a HEIF image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeifBackend {
    /// libheif.
    Libheif,
    /// ffmpeg fallback.
    Ffmpeg,
}

/// A decoded HEIF primary image (untransformed).
#[derive(Debug)]
pub struct HeifDecoded {
    /// 8-bit RGB pixels.
    pub image: RgbImage,
    /// Embedded ICC profile.
    pub icc: Option<Vec<u8>>,
    /// `nclx` colour description.
    pub nclx: Option<Nclx>,
    /// Which decoder was used.
    pub backend: HeifBackend,
}

/// Decodes the primary image of a HEIF/AVIF file held in memory.
pub fn decode(
    data: &[u8],
    limits: &Limits,
    ffmpeg: Option<&FfmpegConfig>,
    scratch: &Path,
) -> Result<HeifDecoded> {
    let parsed = isobmff::parse(data);
    if let Some(p) = &parsed {
        limits.check_pixels(u64::from(p.width), u64::from(p.height))?;
        if let Layout::Grid { rows, cols, .. } = &p.layout {
            if rows.saturating_mul(*cols) > MAX_TILES {
                return Err(MediaError::Decode(format!("{rows}x{cols} tiles")));
            }
            limits.check_pixels(
                u64::from(*cols) * u64::from(p.tile_width),
                u64::from(*rows) * u64::from(p.tile_height),
            )?;
        }
    }
    let crop = parsed.as_ref().and_then(|p| p.crop);
    #[cfg(feature = "heif")]
    {
        // `set_ignore_transformations` also skips `clap`; the crop is applied here.
        match libheif_decode(data, limits) {
            Ok(d) => return apply_crop(d, crop),
            Err(e) => tracing::debug!("libheif cannot decode ({e}); trying ffmpeg"),
        }
    }
    let p = parsed.ok_or_else(|| MediaError::Decode("no decodable HEIF primary image".into()))?;
    let Some(ff) = ffmpeg else {
        return Err(MediaError::Unsupported(
            "HEIF decoding needs libheif with codec support or ffmpeg".into(),
        ));
    };
    apply_crop(ffmpeg_decode(data, &p, ff, scratch)?, crop)
}

/// Cuts the clean aperture out of the decoded image.
fn apply_crop(mut d: HeifDecoded, crop: Option<isobmff::Rect>) -> Result<HeifDecoded> {
    let Some(r) = crop else { return Ok(d) };
    let (w, h) = d.image.dimensions();
    if u64::from(r.x) + u64::from(r.width) > u64::from(w)
        || u64::from(r.y) + u64::from(r.height) > u64::from(h)
    {
        return Err(MediaError::Decode(format!(
            "HEIF clean aperture {}x{}+{}+{} outside the {w}x{h} image",
            r.width, r.height, r.x, r.y
        )));
    }
    if (r.x, r.y, r.width, r.height) != (0, 0, w, h) {
        d.image = image::imageops::crop_imm(&d.image, r.x, r.y, r.width, r.height).to_image();
    }
    Ok(d)
}

#[cfg(feature = "heif")]
fn libheif_decode(data: &[u8], limits: &Limits) -> Result<HeifDecoded> {
    use libheif_rs::{
        ColorSpace, DecodingOptions, HeifContext, LibHeif, RgbChroma, SecurityLimits,
    };

    let err = |e: libheif_rs::HeifError| MediaError::Decode(format!("libheif: {e}"));
    let lib = LibHeif::new();
    let mut ctx = HeifContext::new().map_err(err)?;
    let mut sl = SecurityLimits::new();
    sl.set_max_image_size_pixels(limits.max_pixels);
    sl.set_max_number_of_tiles(u64::from(MAX_TILES));
    ctx.set_security_limits(&sl).map_err(err)?;
    ctx.read_bytes(data).map_err(err)?;
    let handle = ctx.primary_image_handle().map_err(err)?;
    limits.check_pixels(u64::from(handle.width()), u64::from(handle.height()))?;
    let mut opts = DecodingOptions::new()
        .ok_or_else(|| MediaError::Decode("libheif: cannot allocate decoding options".into()))?;
    opts.set_ignore_transformations(true);
    opts.set_convert_hdr_to_8bit(true);
    let img = lib
        .decode(&handle, ColorSpace::Rgb(RgbChroma::Rgb), Some(opts))
        .map_err(err)?;
    let planes = img.planes();
    let plane = planes
        .interleaved
        .ok_or_else(|| MediaError::Decode("libheif: no interleaved plane".into()))?;
    let (w, h) = (plane.width, plane.height);
    let row = w as usize * 3;
    let mut buf = Vec::with_capacity(row * h as usize);
    for y in 0..h as usize {
        let start = y * plane.stride;
        let line = plane
            .data
            .get(start..start + row)
            .ok_or_else(|| MediaError::Decode("libheif: short plane".into()))?;
        buf.extend_from_slice(line);
    }
    let image = RgbImage::from_raw(w, h, buf)
        .ok_or_else(|| MediaError::Decode("libheif: bad buffer".into()))?;
    let icc = handle.color_profile_raw().map(|p| p.data);
    let nclx = handle.color_profile_nclx().map(|n| Nclx {
        primaries: n.color_primaries() as u16,
        transfer: n.transfer_characteristics() as u16,
        matrix: n.matrix_coefficients() as u16,
        full_range: n.full_range_flag() != 0,
    });
    Ok(HeifDecoded {
        image,
        icc,
        nclx,
        backend: HeifBackend::Libheif,
    })
}

/// Whether libheif in this build can decode HEVC (libde265 was found at build time).
pub fn libheif_has_hevc() -> bool {
    #[cfg(feature = "heif")]
    {
        let lib = libheif_rs::LibHeif::new();
        !lib.decoder_descriptors(8, Some(libheif_rs::CompressionFormat::Hevc))
            .is_empty()
    }
    #[cfg(not(feature = "heif"))]
    {
        false
    }
}

fn ffmpeg_decode(
    data: &[u8],
    p: &HeifImage,
    ff: &FfmpegConfig,
    scratch: &Path,
) -> Result<HeifDecoded> {
    let samples: Vec<&[u8]> = match &p.layout {
        Layout::Single(r) => vec![data.get(r.clone()).ok_or_else(short)?],
        Layout::Grid { tiles, .. } => tiles
            .iter()
            .map(|r| data.get(r.clone()).ok_or_else(short))
            .collect::<Result<_>>()?,
    };
    let (stream, demuxer) = match p.codec {
        Codec::Hevc => (isobmff::hevc_annexb(&p.config, &samples), "hevc"),
        Codec::Av1 => (isobmff::av1_obu_stream(&p.config, &samples), "obu"),
    };
    let stream =
        stream.ok_or_else(|| MediaError::Decode("malformed codec configuration".into()))?;

    let tmp = tempfile::Builder::new()
        .prefix("heif-")
        .suffix(if demuxer == "hevc" { ".hevc" } else { ".obu" })
        .tempfile_in(scratch)
        .map_err(|e| MediaError::io(scratch, e))?;
    tmp.as_file()
        .write_all(&stream)
        .map_err(|e| MediaError::io(tmp.path(), e))?;

    let mut args = ff.ffmpeg_args();
    args.extend(crate::os_args!["-f", demuxer, "-i"]);
    args.push(ffmpeg::file_url(tmp.path())?);
    if let Some(vf) = p.nclx.map(scale_filter) {
        args.extend(crate::os_args!["-vf", vf]);
    }
    // `-pix_fmt rgb24`: without it ffmpeg picks the PPM encoder's 16-bit `rgb48be`
    // for 10/12-bit sources (maxval 65535), which `parse_ppm_stream` rejects.
    args.extend(crate::os_args![
        "-vsync",
        "passthrough",
        "-an",
        "-f",
        "image2pipe",
        "-c:v",
        "ppm",
        "-pix_fmt",
        "rgb24",
        "pipe:1"
    ]);
    let n = samples.len() as u64;
    let per_frame = (u64::from(p.tile_width) + 64) * (u64::from(p.tile_height) + 64) * 3 + 64;
    let cap = usize::try_from(n.saturating_mul(per_frame)).unwrap_or(usize::MAX);
    let out = ffmpeg::run_ok(&ff.ffmpeg, &args, cap, ff.timeout())?;
    let frames = parse_ppm_stream(&out)?;
    if frames.len() as u64 != n {
        return Err(MediaError::Decode(format!(
            "ffmpeg decoded {} of {n} HEIF tiles",
            frames.len()
        )));
    }
    let image = match &p.layout {
        Layout::Single(_) => frames.into_iter().next().ok_or_else(short)?,
        Layout::Grid { rows, cols, .. } => assemble(frames, *rows, *cols, p.width, p.height)?,
    };
    Ok(HeifDecoded {
        image,
        icc: p.icc.clone(),
        nclx: p.nclx,
        backend: HeifBackend::Ffmpeg,
    })
}

fn short() -> MediaError {
    MediaError::Decode("HEIF item data outside the file".into())
}

/// `scale` options telling ffmpeg how to convert YCbCr to RGB for this `nclx`. The
/// `nclx` range flag applies even when the matrix is unspecified (then ffmpeg's
/// default, BT.601, is used, as by libheif).
fn scale_filter(n: Nclx) -> String {
    let range = if n.full_range { "full" } else { "limited" };
    let matrix = match n.matrix {
        1 => Some("bt709"),
        5 | 6 => Some("bt601"),
        9 | 10 => Some("bt2020"),
        _ => None,
    };
    match matrix {
        Some(m) => format!("scale=in_range={range}:in_color_matrix={m}"),
        None => format!("scale=in_range={range}"),
    }
}

/// Splits a concatenation of binary PPM (`P6`, maxval 255) images.
fn parse_ppm_stream(mut d: &[u8]) -> Result<Vec<RgbImage>> {
    let bad = || MediaError::Decode("malformed PPM from ffmpeg".into());
    let mut out = Vec::new();
    while !d.is_empty() {
        let mut fields = Vec::with_capacity(4);
        let mut p = 0usize;
        while fields.len() < 4 {
            while d.get(p).is_some_and(u8::is_ascii_whitespace) {
                p += 1;
            }
            let start = p;
            while d.get(p).is_some_and(|c| !c.is_ascii_whitespace()) {
                p += 1;
            }
            if start == p {
                return Err(bad());
            }
            fields.push(std::str::from_utf8(&d[start..p]).map_err(|_| bad())?);
        }
        p += 1; // single whitespace after maxval
        if fields[0] != "P6" || fields[3] != "255" {
            return Err(bad());
        }
        let w: u32 = fields[1].parse().map_err(|_| bad())?;
        let h: u32 = fields[2].parse().map_err(|_| bad())?;
        let len = (w as usize)
            .checked_mul(h as usize)
            .and_then(|x| x.checked_mul(3))
            .ok_or_else(bad)?;
        let px = d.get(p..p + len).ok_or_else(bad)?;
        out.push(RgbImage::from_raw(w, h, px.to_vec()).ok_or_else(bad)?);
        d = &d[p + len..];
    }
    Ok(out)
}

fn assemble(
    tiles: Vec<RgbImage>,
    rows: u32,
    cols: u32,
    width: u32,
    height: u32,
) -> Result<RgbImage> {
    let (tw, th) = tiles
        .first()
        .map(RgbImage::dimensions)
        .ok_or_else(|| MediaError::Decode("no tiles".into()))?;
    if tiles.iter().any(|t| t.dimensions() != (tw, th)) {
        return Err(MediaError::Decode("HEIF tiles differ in size".into()));
    }
    if u64::from(tw) * u64::from(cols) < u64::from(width)
        || u64::from(th) * u64::from(rows) < u64::from(height)
    {
        return Err(MediaError::Decode(
            "HEIF grid smaller than its output size".into(),
        ));
    }
    let mut canvas = RgbImage::new(width, height);
    for (i, tile) in tiles.iter().enumerate() {
        let (r, c) = (i as u32 / cols, i as u32 % cols);
        let (x0, y0) = (c * tw, r * th);
        if x0 >= width || y0 >= height {
            continue;
        }
        let w = tw.min(width - x0);
        let h = th.min(height - y0);
        let view = image::imageops::crop_imm(tile, 0, 0, w, h);
        image::imageops::replace(&mut canvas, &view.to_image(), i64::from(x0), i64::from(y0));
    }
    Ok(canvas)
}
