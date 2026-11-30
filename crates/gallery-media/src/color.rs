//! Colour management: sources with an embedded ICC profile (Display P3, AdobeRGB, …)
//! are converted to sRGB, the only space derivatives use.

use image::RgbImage;
use moxcms::{ColorProfile, DataColorSpace, Layout, TransformOptions};

/// What [`to_srgb`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorOutcome {
    /// Pixels were converted from the source profile.
    Converted,
    /// Converting to sRGB changed no pixel by more than ±1 (an sRGB profile, or an
    /// image whose colours map to themselves); the original pixels were kept.
    AlreadySrgb,
    /// No profile.
    NoProfile,
    /// The profile could not be used (unparsable, not RGB); pixels left as they are.
    Ignored,
}

/// Largest ICC profile accepted.
const MAX_ICC: usize = 4 << 20;

/// Converts `img` in place from the colour space described by `icc` to sRGB.
pub fn to_srgb(img: &mut RgbImage, icc: Option<&[u8]>) -> ColorOutcome {
    let Some(icc) = icc.filter(|b| !b.is_empty()) else {
        return ColorOutcome::NoProfile;
    };
    if icc.len() > MAX_ICC {
        return ColorOutcome::Ignored;
    }
    let Ok(src) = ColorProfile::new_from_slice(icc) else {
        tracing::debug!("unparsable ICC profile ignored");
        return ColorOutcome::Ignored;
    };
    convert_with(img, &src)
}

/// Converts from a known profile (used for HEIF `nclx` Display P3).
pub fn convert_with(img: &mut RgbImage, src: &ColorProfile) -> ColorOutcome {
    if src.color_space != DataColorSpace::Rgb {
        return ColorOutcome::Ignored;
    }
    let dst = ColorProfile::new_srgb();
    let Ok(t) =
        src.create_transform_8bit(Layout::Rgb, &dst, Layout::Rgb, TransformOptions::default())
    else {
        return ColorOutcome::Ignored;
    };
    // Always transformed (a sparse check could miss a non-identity LUT); the
    // original pixels are kept when the result is within ±1 everywhere.
    let mut out = vec![0u8; img.as_raw().len()];
    if t.transform(img.as_raw(), &mut out).is_err() {
        return ColorOutcome::Ignored;
    }
    if img
        .as_raw()
        .iter()
        .zip(&out)
        .all(|(a, b)| a.abs_diff(*b) <= 1)
    {
        return ColorOutcome::AlreadySrgb;
    }
    img.copy_from_slice(&out);
    ColorOutcome::Converted
}

/// Display P3 (for HEIF `nclx` primaries 12 without an ICC profile).
pub fn display_p3() -> ColorProfile {
    ColorProfile::new_display_p3()
}
