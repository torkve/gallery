//! Colour adjustments: a port of Shotwell 0.30.14's `PixelTransformationBundle` /
//! `PixelTransformer` (`src/ColorTransformation.vala`) and its C kernels
//! (`src/_transformation.c`).
//!
//! Shotwell keeps the eight adjustments in a `Gee.HashMap<int, …>` keyed by
//! `PixelTransformationType`; with `direct_hash` and 11 buckets its iteration order is
//! the key order, so the transformer applies, in this order: tone expansion, shadows,
//! highlights (all HSV remap tables of the light value), temperature, tint,
//! saturation, exposure, contrast (all 4×4 RGB matrices). `build_optimized_
//! transformations` skips identities and composes neighbours of the same kind, so a
//! pixel goes through at most one composed HSV table and one composed matrix, with no
//! clamping between the matrices. Everything is `f32`, evaluated in the same order as
//! the C code (x86-64 SSE, no FMA), so the results are bit-identical to Shotwell's.
//!
//! Quantisation is Shotwell's: input bytes through `rgb_lookup_table` (`i / 255.0f`),
//! output `(uchar)(v * 255.0f)` — truncation, so even an HSV round trip can lower a
//! channel by one, exactly as in Shotwell.

use gallery_types::edits::Adjustments;
use image::RgbImage;

/// `rgb_lookup_table` in `ColorTransformation.vala`: `i / 255.0f` for every byte.
pub(crate) const RGB_LOOKUP: [f32; 256] = {
    let mut t = [0.0f32; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = i as f32 / 255.0;
        i += 1;
    }
    t
};

/// A compiled set of colour adjustments (Shotwell's `PixelTransformer` after
/// `build_optimized_transformations`).
#[derive(Debug, Clone, PartialEq)]
pub struct ColorTransform {
    /// Composed light-value remap table (expansion → shadows → highlights).
    hsv: Option<Box<[f32; 256]>>,
    /// Composed row-major 4×4 matrix (temperature → tint → saturation → exposure →
    /// contrast).
    rgb: Option<[f32; 16]>,
}

/// Shotwell's identity 4×4 matrix (`RGBTransformation` constructor).
const IDENTITY: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, //
    0.0, 1.0, 0.0, 0.0, //
    0.0, 0.0, 1.0, 0.0, //
    0.0, 0.0, 0.0, 1.0,
];

/// Non-finite values (never accepted by `Edits::validate`) count as 0.
fn finite(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

/// `ExpansionTransformation.from_extrema` + `build_remap_table`; `None` when it is the
/// identity (`low == 0 && high == 255`).
pub(crate) fn expansion_table(black: i32, white: i32) -> Option<[f32; 256]> {
    let mut white = white.clamp(0, 255);
    let mut black = black.clamp(0, 255);
    if black == white {
        if black == 0 {
            white = 1;
        } else if white == 255 {
            black = 254;
        } else {
            black = white - 1;
        }
    }
    if black == 0 && white == 255 {
        return None;
    }
    Some(remap_table_for_kinks(black, white))
}

/// `ExpansionTransformation.build_remap_table` for kinks already chosen.
pub(crate) fn remap_table_for_kinks(low_kink: i32, high_kink: i32) -> [f32; 256] {
    let mut t = [0.0f32; 256];
    let low_kink_f = low_kink as f32 / 255.0;
    let high_kink_f = high_kink as f32 / 255.0;
    let slope = 1.0 / (high_kink_f - low_kink_f);
    let intercept = -(low_kink_f / (high_kink_f - low_kink_f));
    let mut i: i32 = 0;
    while i <= low_kink && i < 256 {
        t[i as usize] = 0.0;
        i += 1;
    }
    while i < high_kink && i < 256 {
        t[i as usize] = slope * (i as f32 / 255.0) + intercept;
        i += 1;
    }
    while i < 256 {
        t[i as usize] = 1.0;
        i += 1;
    }
    t
}

/// `HermiteGammaApproximationFunction(1.0).evaluate`.
fn hermite(x: f32) -> f32 {
    // nonzero_interval_upper = 1.0f.clamp(0.1f, 1.0f); x_scale = 1.0f / upper.
    let upper = 1.0f32;
    let x_scale = 1.0f32 / upper;
    if x < 0.0 || x > upper {
        0.0
    } else {
        let v = x_scale * x;
        let dep = 6.0f32 * ((v * v * v) - (2.0f32 * (v * v)) + v);
        dep.clamp(0.0, 1.0)
    }
}

/// `ShadowDetailTransformation(intensity)`; `None` when `intensity == 0`.
pub(crate) fn shadows_table(intensity: f32) -> Option<[f32; 256]> {
    if intensity == 0.0 {
        return None;
    }
    let intensity_adj = (intensity / 32.0f32).clamp(0.0, 1.0);
    let effect_shift = 0.5f32 * intensity_adj;
    let mut t = [0.0f32; 256];
    for (i, v) in t.iter_mut().enumerate() {
        let x = i as f32 / 255.0;
        let weight = hermite(x);
        *v = (weight * (x + effect_shift)) + ((1.0 - weight) * x);
    }
    Some(t)
}

/// `HighlightDetailTransformation(intensity)`; `None` when `intensity == 0`.
pub(crate) fn highlights_table(intensity: f32) -> Option<[f32; 256]> {
    if intensity == 0.0 {
        return None;
    }
    let intensity_adj = (intensity / -32.0f32).clamp(0.0, 1.0);
    let effect_shift = 0.5f32 * intensity_adj;
    let mut t = [0.0f32; 256];
    for (i, v) in t.iter_mut().enumerate() {
        let x = i as f32 / 255.0;
        let weight = hermite(1.0 - x);
        *v = (weight * (x - effect_shift)) + ((1.0 - weight) * x);
    }
    Some(t)
}

/// `TemperatureTransformation`; `None` for the identity.
pub(crate) fn temperature_matrix(param: f32) -> Option<[f32; 16]> {
    let p = param.clamp(-16.0, 16.0);
    if p == 0.0 {
        return None;
    }
    let a = (p / 16.0) * 0.33f32;
    let mut m = IDENTITY;
    m[11] -= a;
    m[7] += a / 2.0;
    m[3] += a / 2.0;
    Some(m)
}

/// `TintTransformation`; `None` for the identity.
pub(crate) fn tint_matrix(param: f32) -> Option<[f32; 16]> {
    let p = param.clamp(-16.0, 16.0);
    if p == 0.0 {
        return None;
    }
    let a = (p / 16.0) * 0.25f32;
    let mut m = IDENTITY;
    m[11] -= a / 2.0;
    m[7] += a;
    m[3] -= a / 2.0;
    Some(m)
}

/// `SaturationTransformation`; `None` for the identity.
pub(crate) fn saturation_matrix(param: f32) -> Option<[f32; 16]> {
    let p = param.clamp(-16.0, 16.0);
    if p == 0.0 {
        return None;
    }
    let a = p / 16.0 + 1.0;
    let one_third = 0.333_333_3f32;
    let off = (1.0 - a) * one_third;
    let mut m = IDENTITY;
    m[0] = off + a;
    m[1] = off;
    m[2] = off;
    m[4] = off;
    m[5] = off + a;
    m[6] = off;
    m[8] = off;
    m[9] = off;
    m[10] = off + a;
    Some(m)
}

/// `ExposureTransformation`; `None` for the identity.
pub(crate) fn exposure_matrix(param: f32) -> Option<[f32; 16]> {
    let p = param.clamp(-16.0, 16.0);
    if p == 0.0 {
        return None;
    }
    let a = ((p + 16.0) / 32.0) + 0.5;
    let mut m = IDENTITY;
    m[0] = a;
    m[5] = a;
    m[10] = a;
    Some(m)
}

/// `ContrastTransformation`; `None` for the identity.
pub(crate) fn contrast_matrix(param: f32) -> Option<[f32; 16]> {
    let p = param.clamp(-16.0, 16.0);
    if p == 0.0 {
        return None;
    }
    let adj = (p / 16.0) * 0.5f32;
    let coeff = 1.0 + adj;
    let offset = adj / -2.0;
    let mut m = IDENTITY;
    m[0] = coeff;
    m[5] = coeff;
    m[10] = coeff;
    m[3] = offset;
    m[7] = offset;
    m[11] = offset;
    Some(m)
}

/// `HSVTransformation.compose_with`: `pre` followed by `next`.
pub(crate) fn compose_tables(pre: &mut [f32; 256], next: &[f32; 256]) {
    for v in pre.iter_mut() {
        let idx = table_index(*v);
        *v = next[idx].clamp(0.0, 1.0);
    }
}

/// `RGBTransformation.compose_with`: `pre` (this) followed by `next` (other), i.e.
/// `next × pre`, summed left to right as in the Vala source.
pub(crate) fn compose_matrices(pre: &mut [f32; 16], next: &[f32; 16]) {
    let t = next;
    let m = *pre;
    let mut r = [0.0f32; 16];
    for row in 0..4 {
        for col in 0..4 {
            r[row * 4 + col] = (t[row * 4] * m[col])
                + (t[row * 4 + 1] * m[4 + col])
                + (t[row * 4 + 2] * m[8 + col])
                + (t[row * 4 + 3] * m[12 + col]);
        }
    }
    *pre = r;
}

/// `(int)(v * 255.0f)` as a table index. Shotwell's values are always in `[0, 1]`;
/// anything else (which would be undefined behaviour in C) is clamped.
#[inline]
fn table_index(v: f32) -> usize {
    let i = (v * 255.0) as i32;
    i.clamp(0, 255) as usize
}

/// `hsv_analytic_pixel_init_from_rgb`.
#[inline]
pub(crate) fn rgb_to_hsv(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = cmax(cmax(r, g), b);
    let min = cmin(cmin(r, g), b);
    let light = max;
    let delta = max - min;
    let sat = if max != 0.0 { delta / max } else { 0.0 };
    if sat == 0.0 {
        return (0.0, sat, light);
    }
    let mut hue = if r == max {
        (g - b) / delta
    } else if g == max {
        2.0 + ((b - r) / delta)
    } else {
        // `else if (p->blue == max_component)`: always true here.
        4.0 + ((r - g) / delta)
    };
    hue *= 60.0;
    if hue < 0.0 {
        hue += 360.0;
    }
    hue /= 360.0;
    (clamp01(hue), clamp01(sat), clamp01(light))
}

/// `hsv_analytic_pixel_to_rgb`.
#[inline]
pub(crate) fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (f32, f32, f32) {
    if s == 0.0 {
        return (v, v, v);
    }
    let mut hue_denorm = h * 360.0;
    if hue_denorm == 360.0 {
        hue_denorm = 0.0;
    }
    let hue_hexant = hue_denorm / 60.0;
    let hexant_i = hue_hexant as i32;
    let hexant_f = hue_hexant - hexant_i as f32;
    let p = v * (1.0 - s);
    let q = v * (1.0 - (s * hexant_f));
    let t = v * (1.0 - (s * (1.0 - hexant_f)));
    match hexant_i {
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        5 => (v, p, q),
        // 0; anything else is g_assert_not_reached() in Shotwell.
        _ => (v, t, p),
    }
}

/// GLib `MAX(a, b)`.
#[inline]
fn cmax(a: f32, b: f32) -> f32 {
    if a > b { a } else { b }
}

/// GLib `MIN(a, b)`.
#[inline]
fn cmin(a: f32, b: f32) -> f32 {
    if a < b { a } else { b }
}

/// GLib `CLAMP(x, 0, 1)`.
#[inline]
fn clamp01(x: f32) -> f32 {
    x.clamp(0.0, 1.0)
}

/// `(guchar)(v * 255.0f)` for `v` in `[0, 1]`.
#[inline]
fn quantize(v: f32) -> u8 {
    (v * 255.0) as u8
}

impl ColorTransform {
    /// Compiles `adj` the way Shotwell's `PixelTransformationBundle.load` +
    /// `generate_transformer` + `build_optimized_transformations` do. Out-of-range
    /// values are clamped where Shotwell clamps them; non-finite values count as 0.
    pub fn new(adj: &Adjustments) -> Self {
        let tables = [
            expansion_table(
                i32::from(adj.expansion.black),
                i32::from(adj.expansion.white),
            ),
            shadows_table(finite(adj.shadows)),
            highlights_table(finite(adj.highlights)),
        ];
        let mut hsv: Option<Box<[f32; 256]>> = None;
        for t in tables.into_iter().flatten() {
            match hsv.as_mut() {
                Some(pre) => compose_tables(pre, &t),
                None => hsv = Some(Box::new(t)),
            }
        }
        let matrices = [
            temperature_matrix(finite(adj.temperature)),
            tint_matrix(finite(adj.tint)),
            saturation_matrix(finite(adj.saturation)),
            exposure_matrix(finite(adj.exposure)),
            contrast_matrix(finite(adj.contrast)),
        ];
        let mut rgb: Option<[f32; 16]> = None;
        for m in matrices.into_iter().flatten() {
            match rgb.as_mut() {
                Some(pre) => compose_matrices(pre, &m),
                None => rgb = Some(m),
            }
        }
        Self { hsv, rgb }
    }

    /// Whether no transformation is left after optimisation. Shotwell still runs the
    /// (empty) transformer then, which re-quantises every byte — a no-op, because
    /// `(uchar)((i / 255.0f) * 255.0f) == i` for every byte (tested).
    pub fn is_identity(&self) -> bool {
        self.hsv.is_none() && self.rgb.is_none()
    }

    /// Transforms one pixel (`pixel_transformer_apply_transformation` for one pixel).
    #[inline]
    pub fn apply_pixel(&self, px: [u8; 3]) -> [u8; 3] {
        let mut r = RGB_LOOKUP[usize::from(px[0])];
        let mut g = RGB_LOOKUP[usize::from(px[1])];
        let mut b = RGB_LOOKUP[usize::from(px[2])];
        if let Some(table) = &self.hsv {
            let (h, s, v) = rgb_to_hsv(r, g, b);
            let v = table[table_index(v)].clamp(0.0, 1.0);
            (r, g, b) = hsv_to_rgb(h, s, v);
        }
        if let Some(m) = &self.rgb {
            let nr = (r * m[0] + g * m[1] + b * m[2] + m[3]).clamp(0.0, 1.0);
            let ng = (r * m[4] + g * m[5] + b * m[6] + m[7]).clamp(0.0, 1.0);
            let nb = (r * m[8] + g * m[9] + b * m[10] + m[11]).clamp(0.0, 1.0);
            (r, g, b) = (nr, ng, nb);
        }
        [quantize(r), quantize(g), quantize(b)]
    }

    /// Transforms `img` in place, splitting rows over a few threads for large images.
    pub fn apply(&self, img: &mut RgbImage) {
        if self.is_identity() {
            return;
        }
        let width = img.width() as usize;
        super::par_rows(img, width * 3, |row| {
            for px in row.as_chunks_mut::<3>().0 {
                let out = self.apply_pixel([px[0], px[1], px[2]]);
                px.copy_from_slice(&out);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gallery_types::edits::ToneExpansion;

    #[test]
    fn lookup_table_round_trips_every_byte() {
        // Makes the empty transformer (and `is_identity` skipping it) exact.
        for i in 0..=255u8 {
            assert_eq!(quantize(RGB_LOOKUP[usize::from(i)]), i);
        }
    }

    #[test]
    fn identity_parameters_compile_to_nothing() {
        assert!(ColorTransform::new(&Adjustments::default()).is_identity());
        // Highlights > 0 is outside Shotwell's slider but not an identity there either.
        let t = ColorTransform::new(&Adjustments {
            highlights: 1.0,
            ..Adjustments::default()
        });
        assert!(!t.is_identity());
        let t = ColorTransform::new(&Adjustments {
            expansion: ToneExpansion {
                black: 0,
                white: 255,
            },
            exposure: f32::NAN,
            ..Adjustments::default()
        });
        assert!(t.is_identity());
    }
}
