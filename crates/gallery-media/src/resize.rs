//! High-quality downscaling (fast_image_resize, Lanczos3) and JPEG encoding.

use std::io::Write;

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::{ImageEncoder, RgbImage};

use crate::error::{MediaError, Result};

/// Size that fits `(w, h)` into a `max_edge` square keeping the aspect ratio; never
/// upscales and never returns a zero dimension.
pub fn fit(w: u32, h: u32, max_edge: u32) -> (u32, u32) {
    let max_edge = max_edge.max(1);
    if w <= max_edge && h <= max_edge {
        return (w.max(1), h.max(1));
    }
    let (w64, h64, m) = (u64::from(w), u64::from(h), u64::from(max_edge));
    if w >= h {
        let nh = (h64 * m + w64 / 2) / w64.max(1);
        (max_edge, nh.clamp(1, m) as u32)
    } else {
        let nw = (w64 * m + h64 / 2) / h64.max(1);
        (nw.clamp(1, m) as u32, max_edge)
    }
}

/// Downscales `img` so its longest edge is at most `max_edge` (a copy when it already
/// fits).
pub fn resize_to_fit(img: &RgbImage, max_edge: u32) -> Result<RgbImage> {
    let (w, h) = img.dimensions();
    let (nw, nh) = fit(w, h, max_edge);
    resize_exact(img, nw, nh)
}

/// Resamples `img` to exactly `nw × nh`.
pub fn resize_exact(img: &RgbImage, nw: u32, nh: u32) -> Result<RgbImage> {
    let (w, h) = img.dimensions();
    if (w, h) == (nw, nh) {
        return Ok(img.clone());
    }
    let src = ImageRef::new(w, h, img.as_raw(), PixelType::U8x3)
        .map_err(|e| MediaError::Encode(format!("resize source: {e}")))?;
    let mut dst = Image::new(nw, nh, PixelType::U8x3);
    let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
    Resizer::new()
        .resize(&src, &mut dst, &opts)
        .map_err(|e| MediaError::Encode(format!("resize: {e}")))?;
    RgbImage::from_raw(nw, nh, dst.into_vec())
        .ok_or_else(|| MediaError::Encode("resize produced a short buffer".into()))
}

/// Encodes `img` as baseline JPEG into `out`.
pub fn encode_jpeg(img: &RgbImage, quality: u8, out: impl Write) -> Result<()> {
    image::codecs::jpeg::JpegEncoder::new_with_quality(out, quality.clamp(1, 100))
        .write_image(
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| MediaError::Encode(format!("jpeg: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_aspect_and_never_upscales() {
        assert_eq!(fit(4000, 3000, 256), (256, 192));
        assert_eq!(fit(3000, 4000, 256), (192, 256));
        assert_eq!(fit(100, 50, 256), (100, 50));
        assert_eq!(fit(10000, 1, 256), (256, 1));
        assert_eq!(fit(0, 0, 256), (1, 1));
    }
}
