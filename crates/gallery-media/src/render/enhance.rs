//! Auto-enhance: Shotwell 0.30.14's `Photo.get_enhance_transformations` and
//! `AutoEnhance.create_auto_enhance_adjustments` (`src/ColorTransformation.vala`).
//!
//! Shotwell analyses the unedited, unrotated backing image scaled with
//! `Scaling.for_best_fit (360)` (long edge exactly 360 — this scaling also enlarges
//! small images) and `gdk_pixbuf_scale_simple (BILINEAR)` ([`analysis_image`]). From
//! the histogram of the HSV value (the largest channel) it either
//!
//! * lifts the shadows — when more than 40 % of the pixels lie in levels 8…100, or
//!   more than 20 % do and the median of that range is below 30 — by
//!   `0.4 · 32 · (100 - mean) / 92` and expands only the top end (white point: the
//!   highest level with more than 2 % of the pixels above it), or
//! * expands the tones between the 2 % and 98 % quantiles.
//!
//! Every other adjustment is reset to zero.
//!
//! Not reproduced: Shotwell skips the scaling when the photo's *edited* size happens
//! to equal the best-fit size (`is_scaled` in `get_pixbuf_with_options` compares the
//! edited dimensions), and then analyses the raw image at full size.

use gallery_types::edits::{Adjustments, ToneExpansion};
use image::RgbImage;

use super::pixbuf_scale;

/// Long edge of Shotwell's analysis image.
pub const ANALYSIS_EDGE: u32 = 360;

/// The adjustments Shotwell's "Enhance" computes for `raw`: the unedited pixels of the
/// photo as stored (unrotated, before any edit), at any resolution.
pub fn enhance(raw: &RgbImage) -> Adjustments {
    enhance_analysed(&analysis_image(raw))
}

/// `Dimensions.get_scaled_by_constraint (360, DIMENSIONS)`: long edge 360, the other
/// side `round (side · 360 / long)`, at least 1.
pub fn analysis_size(width: u32, height: u32) -> (u32, u32) {
    let (w, h) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let scale = f64::from(ANALYSIS_EDGE);
    if width >= height {
        let other = (h * (scale / w)).round().max(1.0);
        (ANALYSIS_EDGE, other.min(f64::from(u32::MAX)) as u32)
    } else {
        let other = (w * (scale / h)).round().max(1.0);
        (other.min(f64::from(u32::MAX)) as u32, ANALYSIS_EDGE)
    }
}

/// Shotwell's analysis copy of `raw` (see the module documentation).
pub fn analysis_image(raw: &RgbImage) -> RgbImage {
    let (w, h) = analysis_size(raw.width(), raw.height());
    pixbuf_scale::scale_simple_bilinear(raw, w, h)
}

/// `IntensityHistogram`: cumulative probabilities of the quantised HSV value.
struct IntensityHistogram {
    cumulative: [f32; 256],
}

impl IntensityHistogram {
    fn new(img: &RgbImage) -> Self {
        // HSV value = max(r, g, b) / 255, quantised back with (int)(v * 255.0f): the
        // round trip is exact for every byte, so the bucket is the largest channel.
        let mut counts = [0u64; 256];
        for px in img.pixels() {
            let m = px[0].max(px[1]).max(px[2]);
            counts[usize::from(m)] += 1;
        }
        // `(float)(pixbuf.width * pixbuf.height)` — an int product in Shotwell.
        let pixel_count = (u64::from(img.width()) * u64::from(img.height())) as f32;
        let mut cumulative = [0.0f32; 256];
        let mut accumulator = 0.0f32;
        for (c, n) in cumulative.iter_mut().zip(counts) {
            accumulator += n as f32 / pixel_count;
            *c = accumulator;
        }
        Self { cumulative }
    }

    /// `get_cumulative_probability` (level clamped to 0…255).
    fn at(&self, level: i32) -> f32 {
        self.cumulative[level.clamp(0, 255) as usize]
    }
}

/// `create_auto_enhance_adjustments` on an analysis image.
pub fn enhance_analysed(img: &RgbImage) -> Adjustments {
    const SHADOW_DETECT_MIN_INTENSITY: i32 = 8;
    const SHADOW_DETECT_MAX_INTENSITY: i32 = 100;
    const SHADOW_DETECT_INTENSITY_RANGE: i32 =
        SHADOW_DETECT_MAX_INTENSITY - SHADOW_DETECT_MIN_INTENSITY;
    const SHADOW_MODE_HIGH_DISCARD_MASS: f32 = 0.02;
    const SHADOW_AGGRESSIVENESS_MUL: f32 = 0.4;
    const EMPIRICAL_DARK: i32 = 30;
    const LOW_DISCARD_MASS: f32 = 0.02;
    const HIGH_DISCARD_MASS: f32 = 0.02;

    if img.width() == 0 || img.height() == 0 {
        return Adjustments::default();
    }
    let hist = IntensityHistogram::new(img);
    let pct_in_range =
        100.0f32 * (hist.at(SHADOW_DETECT_MAX_INTENSITY) - hist.at(SHADOW_DETECT_MIN_INTENSITY));
    let shadow_range_mean_prob_val =
        (hist.at(SHADOW_DETECT_MIN_INTENSITY) + hist.at(SHADOW_DETECT_MAX_INTENSITY)) * 0.5;
    let mut shadow_mean_intensity = SHADOW_DETECT_MIN_INTENSITY;
    while shadow_mean_intensity <= SHADOW_DETECT_MAX_INTENSITY {
        if hist.at(shadow_mean_intensity) >= shadow_range_mean_prob_val {
            break;
        }
        shadow_mean_intensity += 1;
    }

    let (black, white, shadows) = if (pct_in_range > 40.0)
        || (pct_in_range > 20.0 && shadow_mean_intensity < EMPIRICAL_DARK)
    {
        let mut effect = ((SHADOW_DETECT_MAX_INTENSITY as f32 - shadow_mean_intensity as f32)
            / SHADOW_DETECT_INTENSITY_RANGE as f32)
            * 32.0;
        effect *= SHADOW_AGGRESSIVENESS_MUL;
        let mut discard_point = 255;
        while discard_point > -1 {
            if (1.0 - hist.at(discard_point)) > SHADOW_MODE_HIGH_DISCARD_MASS {
                break;
            }
            discard_point -= 1;
        }
        // ExpansionTransformation.from_extrema (0, discard_point).
        let white = discard_point.clamp(0, 255);
        let white = if white == 0 { 1 } else { white };
        (0, white, effect)
    } else {
        // new ExpansionTransformation (histogram): no clamping in Shotwell (the loops
        // are bounded here; Shotwell's first one cannot end for an empty histogram).
        let mut low = 0;
        while low < 255 && hist.at(low) < LOW_DISCARD_MASS {
            low += 1;
        }
        let mut high = 255;
        while hist.at(high) > 1.0 - HIGH_DISCARD_MASS && high > 0 {
            high -= 1;
        }
        (low, high, 0.0)
    };
    Adjustments {
        shadows,
        expansion: tone_expansion(black, white),
        ..Adjustments::default()
    }
}

/// Maps Shotwell's kinks to a [`ToneExpansion`] (`black < white`). For `high <= low`
/// (an image whose 2 % and 98 % quantiles coincide) Shotwell's remap table is 0 up to
/// `low` and 1 above, which is exactly the table of `{low, low + 1}`; `low = 255`
/// (Shotwell would render the photo black) becomes `{254, 255}`.
fn tone_expansion(low: i32, high: i32) -> ToneExpansion {
    let low = low.clamp(0, 255);
    let high = high.clamp(0, 255);
    let (black, white) = if high > low {
        (low, high)
    } else if low < 255 {
        (low, low + 1)
    } else {
        (254, 255)
    };
    ToneExpansion {
        black: black as u8,
        white: white as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::adjust::{expansion_table, remap_table_for_kinks};

    #[test]
    fn degenerate_kinks_map_to_the_same_remap_table() {
        for low in 0..255 {
            for high in 0..=low {
                let t = tone_expansion(low, high);
                assert_eq!(
                    expansion_table(i32::from(t.black), i32::from(t.white)),
                    Some(remap_table_for_kinks(low, high)),
                    "{low} {high}"
                );
            }
        }
    }

    #[test]
    fn analysis_size_is_shotwells_best_fit() {
        assert_eq!(analysis_size(6000, 4000), (360, 240));
        assert_eq!(analysis_size(4000, 6000), (240, 360));
        assert_eq!(analysis_size(100, 50), (360, 180));
        assert_eq!(analysis_size(10000, 1), (360, 1));
        assert_eq!(analysis_size(1001, 1000), (360, 360));
    }
}
