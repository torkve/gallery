//! Test-only reference: Shotwell 0.30.14's code transliterated as literally as
//! possible (class structure, copies, composition loop, per-pixel format switching).
//! The optimised implementations are checked against these functions bit for bit.
//!
//! Sources (`third_party/shotwell-src/src/`): `ColorTransformation.vala`,
//! `_transformation.c`, `Photo.vala` (`do_redeye`, `red_reduce_pixel`, the crop clamp in
//! `get_pixbuf_with_options`).

// The transliteration keeps the control flow and types of the Vala and C sources.
#![allow(
    clippy::excessive_precision,
    clippy::needless_range_loop,
    clippy::large_enum_variant,
    clippy::if_same_then_else,
    clippy::explicit_counter_loop
)]

use gallery_types::edits::Adjustments;
use image::RgbImage;

// ---------------------------------------------------------------------------------
// ColorTransformation.vala
// ---------------------------------------------------------------------------------

/// `public const float rgb_lookup_table[]` — written out as `N.0f/255.0f` literals.
fn rgb_lookup_table(i: usize) -> f32 {
    (i as f32) / 255.0f32
}

#[derive(Clone, Copy, Debug)]
pub struct RgbAnalyticPixel {
    pub red: f32,
    pub green: f32,
    pub blue: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct HsvAnalyticPixel {
    pub hue: f32,
    pub saturation: f32,
    pub light_value: f32,
}

macro_rules! c_max {
    ($a:expr, $b:expr) => {{
        let (a, b) = ($a, $b);
        if a > b { a } else { b }
    }};
}
macro_rules! c_min {
    ($a:expr, $b:expr) => {{
        let (a, b) = ($a, $b);
        if a < b { a } else { b }
    }};
}
macro_rules! c_clamp {
    ($x:expr, $lo:expr, $hi:expr) => {{
        let (x, lo, hi) = ($x, $lo, $hi);
        if x > hi {
            hi
        } else if x < lo {
            lo
        } else {
            x
        }
    }};
}

/// `hsv_analytic_pixel_init_from_rgb` (`_transformation.c`).
fn hsv_analytic_pixel_init_from_rgb(p: &RgbAnalyticPixel) -> HsvAnalyticPixel {
    let mut this = HsvAnalyticPixel {
        hue: 0.0,
        saturation: 0.0,
        light_value: 0.0,
    };
    let max_component = c_max!(c_max!(p.red, p.green), p.blue);
    let min_component = c_min!(c_min!(p.red, p.green), p.blue);

    this.light_value = max_component;
    let delta = max_component - min_component;
    this.saturation = if max_component != 0.0f32 {
        delta / max_component
    } else {
        0.0f32
    };
    if this.saturation == 0.0f32 {
        this.hue = 0.0f32;
        return this;
    }

    if p.red == max_component {
        this.hue = (p.green - p.blue) / delta;
    } else if p.green == max_component {
        this.hue = 2.0f32 + ((p.blue - p.red) / delta);
    } else if p.blue == max_component {
        this.hue = 4.0f32 + ((p.red - p.green) / delta);
    }

    this.hue *= 60.0f32;
    if this.hue < 0.0f32 {
        this.hue += 360.0f32;
    }

    this.hue /= 360.0f32;
    this.hue = c_clamp!(this.hue, 0.0f32, 1.0f32);
    this.saturation = c_clamp!(this.saturation, 0.0f32, 1.0f32);
    this.light_value = c_clamp!(this.light_value, 0.0f32, 1.0f32);
    this
}

/// `hsv_analytic_pixel_to_rgb` (`_transformation.c`).
fn hsv_analytic_pixel_to_rgb(this: &HsvAnalyticPixel) -> RgbAnalyticPixel {
    let mut result = RgbAnalyticPixel {
        red: 0.0,
        green: 0.0,
        blue: 0.0,
    };
    if this.saturation == 0.0f32 {
        result.red = this.light_value;
        result.green = this.light_value;
        result.blue = this.light_value;
        return result;
    }

    let mut hue_denorm = this.hue * 360.0f32;
    if hue_denorm == 360.0f32 {
        hue_denorm = 0.0f32;
    }

    let hue_hexant = hue_denorm / 60.0f32;
    let hexant_i_part = hue_hexant as i32;
    let hexant_f_part = hue_hexant - (hexant_i_part as f32);

    let p = this.light_value * (1.0f32 - this.saturation);
    let q = this.light_value * (1.0f32 - (this.saturation * hexant_f_part));
    let t = this.light_value * (1.0f32 - (this.saturation * (1.0f32 - hexant_f_part)));

    match hexant_i_part {
        0 => {
            result.red = this.light_value;
            result.green = t;
            result.blue = p;
        }
        1 => {
            result.red = q;
            result.green = this.light_value;
            result.blue = p;
        }
        2 => {
            result.red = p;
            result.green = this.light_value;
            result.blue = t;
        }
        3 => {
            result.red = p;
            result.green = q;
            result.blue = this.light_value;
        }
        4 => {
            result.red = t;
            result.green = p;
            result.blue = this.light_value;
        }
        5 => {
            result.red = this.light_value;
            result.green = p;
            result.blue = q;
        }
        _ => unreachable!("g_assert_not_reached"),
    }
    result
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CompositionMode {
    RgbMatrix,
    HsvLookup,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PixelFormat {
    Rgb,
    Hsv,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum HsvKind {
    Expansion { low_kink: i32, high_kink: i32 },
    Shadow { intensity: f32 },
    Highlight { intensity: f32 },
}

/// `PixelTransformation` and its subclasses.
#[derive(Clone, Debug)]
pub enum PixelTransformation {
    Rgb {
        matrix_entries: [f32; 16],
        identity: bool,
    },
    Hsv {
        remap_table: [f32; 256],
        kind: HsvKind,
    },
}

fn rgb_base() -> [f32; 16] {
    [
        1.0f32, 0.0f32, 0.0f32, 0.0f32, //
        0.0f32, 1.0f32, 0.0f32, 0.0f32, //
        0.0f32, 0.0f32, 1.0f32, 0.0f32, //
        0.0f32, 0.0f32, 0.0f32, 1.0f32,
    ]
}

fn vala_clamp(x: f32, lo: f32, hi: f32) -> f32 {
    c_clamp!(x, lo, hi)
}

/// `new TintTransformation(client_param)`.
fn tint_transformation(client_param: f32) -> PixelTransformation {
    const INTENSITY_FACTOR: f32 = 0.25f32;
    let mut matrix_entries = rgb_base();
    let mut identity = true;
    let parameter = vala_clamp(client_param, -16.0f32, 16.0f32);
    if parameter != 0.0f32 {
        let mut adjusted_param = parameter / 16.0f32;
        adjusted_param *= INTENSITY_FACTOR;
        matrix_entries[11] -= adjusted_param / 2.0;
        matrix_entries[7] += adjusted_param;
        matrix_entries[3] -= adjusted_param / 2.0;
        identity = false;
    }
    PixelTransformation::Rgb {
        matrix_entries,
        identity,
    }
}

/// `new TemperatureTransformation(client_parameter)`.
fn temperature_transformation(client_parameter: f32) -> PixelTransformation {
    const INTENSITY_FACTOR: f32 = 0.33f32;
    let mut matrix_entries = rgb_base();
    let mut identity = true;
    let parameter = vala_clamp(client_parameter, -16.0f32, 16.0f32);
    if parameter != 0.0f32 {
        let mut adjusted_param = parameter / 16.0f32;
        adjusted_param *= INTENSITY_FACTOR;
        matrix_entries[11] -= adjusted_param;
        matrix_entries[7] += adjusted_param / 2.0;
        matrix_entries[3] += adjusted_param / 2.0;
        identity = false;
    }
    PixelTransformation::Rgb {
        matrix_entries,
        identity,
    }
}

/// `new SaturationTransformation(client_parameter)`.
fn saturation_transformation(client_parameter: f32) -> PixelTransformation {
    let mut matrix_entries = rgb_base();
    let mut identity = true;
    let parameter = vala_clamp(client_parameter, -16.0f32, 16.0f32);
    if parameter != 0.0f32 {
        let mut adjusted_param = parameter / 16.0f32;
        adjusted_param += 1.0f32;
        let one_third = 0.3333333f32;
        matrix_entries[0] = ((1.0f32 - adjusted_param) * one_third) + adjusted_param;
        matrix_entries[1] = (1.0f32 - adjusted_param) * one_third;
        matrix_entries[2] = (1.0f32 - adjusted_param) * one_third;
        matrix_entries[4] = (1.0f32 - adjusted_param) * one_third;
        matrix_entries[5] = ((1.0f32 - adjusted_param) * one_third) + adjusted_param;
        matrix_entries[6] = (1.0f32 - adjusted_param) * one_third;
        matrix_entries[8] = (1.0f32 - adjusted_param) * one_third;
        matrix_entries[9] = (1.0f32 - adjusted_param) * one_third;
        matrix_entries[10] = ((1.0f32 - adjusted_param) * one_third) + adjusted_param;
        identity = false;
    }
    PixelTransformation::Rgb {
        matrix_entries,
        identity,
    }
}

/// `new ExposureTransformation(client_parameter)`.
fn exposure_transformation(client_parameter: f32) -> PixelTransformation {
    let mut matrix_entries = rgb_base();
    let mut identity = true;
    let parameter = vala_clamp(client_parameter, -16.0f32, 16.0f32);
    if parameter != 0.0f32 {
        let adjusted_param = ((parameter + 16.0f32) / 32.0f32) + 0.5f32;
        matrix_entries[0] = adjusted_param;
        matrix_entries[5] = adjusted_param;
        matrix_entries[10] = adjusted_param;
        identity = false;
    }
    PixelTransformation::Rgb {
        matrix_entries,
        identity,
    }
}

/// `new ContrastTransformation(client_parameter)`.
fn contrast_transformation(client_parameter: f32) -> PixelTransformation {
    const MAX_CONTRAST_ADJUSTMENT: f32 = 0.5f32;
    let mut matrix_entries = rgb_base();
    let mut identity = true;
    let parameter = vala_clamp(client_parameter, -16.0f32, 16.0f32);
    if parameter != 0.0f32 {
        let contrast_adjustment = (parameter / 16.0f32) * MAX_CONTRAST_ADJUSTMENT;
        let component_coefficient = 1.0f32 + contrast_adjustment;
        let component_offset = contrast_adjustment / -2.0f32;
        matrix_entries[0] = component_coefficient;
        matrix_entries[5] = component_coefficient;
        matrix_entries[10] = component_coefficient;
        matrix_entries[3] = component_offset;
        matrix_entries[7] = component_offset;
        matrix_entries[11] = component_offset;
        identity = false;
    }
    PixelTransformation::Rgb {
        matrix_entries,
        identity,
    }
}

/// `ExpansionTransformation.build_remap_table`.
fn build_remap_table(low_kink: i32, high_kink: i32) -> [f32; 256] {
    let mut remap_table = [0.0f32; 256];
    let low_kink_f = (low_kink as f32) / 255.0f32;
    let high_kink_f = (high_kink as f32) / 255.0f32;

    let slope = 1.0f32 / (high_kink_f - low_kink_f);
    let intercept = -(low_kink_f / (high_kink_f - low_kink_f));

    let mut i: i32 = 0;
    while i <= low_kink {
        remap_table[i as usize] = 0.0f32;
        i += 1;
    }
    while i < high_kink {
        remap_table[i as usize] = slope * ((i as f32) / 255.0f32) + intercept;
        i += 1;
    }
    while i < 256 {
        remap_table[i as usize] = 1.0f32;
        i += 1;
    }
    remap_table
}

/// `new ExpansionTransformation.from_extrema(black_point, white_point)`.
pub fn expansion_from_extrema(black_point: i32, white_point: i32) -> PixelTransformation {
    let white_point0 = white_point.clamp(0, 255);
    let black_point0 = black_point.clamp(0, 255);
    let (mut black_point, mut white_point) = (black_point0, white_point0);
    if black_point == white_point {
        if black_point == 0 {
            white_point = 1;
        } else if white_point == 255 {
            black_point = 254;
        } else {
            black_point = white_point - 1;
        }
    }
    let low_kink = black_point;
    let high_kink = white_point;
    PixelTransformation::Hsv {
        remap_table: build_remap_table(low_kink, high_kink),
        kind: HsvKind::Expansion {
            low_kink,
            high_kink,
        },
    }
}

/// `new ExpansionTransformation(histogram)`.
fn expansion_from_histogram(histogram: &IntensityHistogram) -> PixelTransformation {
    const LOW_DISCARD_MASS: f32 = 0.02f32;
    const HIGH_DISCARD_MASS: f32 = 0.02f32;
    let low_kink_mass = LOW_DISCARD_MASS;
    let mut low_kink = 0;
    while histogram.get_cumulative_probability(low_kink) < low_kink_mass {
        low_kink += 1;
    }
    let high_kink_mass = 1.0f32 - HIGH_DISCARD_MASS;
    let mut high_kink = 255;
    while (histogram.get_cumulative_probability(high_kink) > high_kink_mass) && (high_kink > 0) {
        high_kink -= 1;
    }
    PixelTransformation::Hsv {
        remap_table: build_remap_table(low_kink, high_kink),
        kind: HsvKind::Expansion {
            low_kink,
            high_kink,
        },
    }
}

/// `HermiteGammaApproximationFunction`.
struct HermiteGammaApproximationFunction {
    x_scale: f32,
    nonzero_interval_upper: f32,
}

impl HermiteGammaApproximationFunction {
    fn new(user_interval_upper: f32) -> Self {
        let nonzero_interval_upper = vala_clamp(user_interval_upper, 0.1f32, 1.0f32);
        Self {
            x_scale: 1.0f32 / nonzero_interval_upper,
            nonzero_interval_upper,
        }
    }

    fn evaluate(&self, x: f32) -> f32 {
        if x < 0.0f32 {
            0.0f32
        } else if x > self.nonzero_interval_upper {
            0.0f32
        } else {
            let indep_var = self.x_scale * x;
            let dep_var = 6.0f32
                * ((indep_var * indep_var * indep_var) - (2.0f32 * (indep_var * indep_var))
                    + (indep_var));
            vala_clamp(dep_var, 0.0f32, 1.0f32)
        }
    }
}

/// `new ShadowDetailTransformation(user_intensity)`.
fn shadow_detail_transformation(user_intensity: f32) -> PixelTransformation {
    const MAX_EFFECT_SHIFT: f32 = 0.5f32;
    const TONAL_WIDTH: f32 = 1.0f32;
    const MAX_PARAMETER: f32 = 32.0f32;
    let intensity = user_intensity;
    let intensity_adj = vala_clamp(intensity / MAX_PARAMETER, 0.0f32, 1.0f32);
    let effect_shift = MAX_EFFECT_SHIFT * intensity_adj;
    let func = HermiteGammaApproximationFunction::new(TONAL_WIDTH);
    let mut remap_table = [0.0f32; 256];
    for i in 0..256 {
        let x = (i as f32) / 255.0f32;
        let weight = func.evaluate(x);
        remap_table[i] = (weight * (x + effect_shift)) + ((1.0f32 - weight) * x);
    }
    PixelTransformation::Hsv {
        remap_table,
        kind: HsvKind::Shadow { intensity },
    }
}

/// `new HighlightDetailTransformation(user_intensity)`.
fn highlight_detail_transformation(user_intensity: f32) -> PixelTransformation {
    const MAX_EFFECT_SHIFT: f32 = 0.5f32;
    const TONAL_WIDTH: f32 = 1.0f32;
    const MIN_PARAMETER: f32 = -32.0f32;
    let intensity = user_intensity;
    let intensity_adj = vala_clamp(intensity / MIN_PARAMETER, 0.0f32, 1.0f32);
    let effect_shift = MAX_EFFECT_SHIFT * intensity_adj;
    let func = HermiteGammaApproximationFunction::new(TONAL_WIDTH);
    let mut remap_table = [0.0f32; 256];
    for i in 0..256 {
        let x = (i as f32) / 255.0f32;
        let weight = func.evaluate(1.0f32 - x);
        remap_table[i] = (weight * (x - effect_shift)) + ((1.0f32 - weight) * x);
    }
    PixelTransformation::Hsv {
        remap_table,
        kind: HsvKind::Highlight { intensity },
    }
}

impl PixelTransformation {
    fn get_composition_mode(&self) -> CompositionMode {
        match self {
            Self::Rgb { .. } => CompositionMode::RgbMatrix,
            Self::Hsv { .. } => CompositionMode::HsvLookup,
        }
    }

    fn get_preferred_format(&self) -> PixelFormat {
        match self {
            Self::Rgb { .. } => PixelFormat::Rgb,
            Self::Hsv { .. } => PixelFormat::Hsv,
        }
    }

    fn is_identity(&self) -> bool {
        match self {
            Self::Rgb { identity, .. } => *identity,
            Self::Hsv { kind, .. } => match *kind {
                HsvKind::Expansion {
                    low_kink,
                    high_kink,
                } => (low_kink == 0) && (high_kink == 255),
                HsvKind::Shadow { intensity } | HsvKind::Highlight { intensity } => {
                    intensity == 0.0f32
                }
            },
        }
    }

    /// `copy()`: RGB copies the matrix into a fresh `RGBTransformation` (whose
    /// `identity` stays true — a Shotwell quirk without effect); HSV subclasses
    /// re-run their constructors.
    fn copy(&self) -> PixelTransformation {
        match self {
            Self::Rgb { matrix_entries, .. } => Self::Rgb {
                matrix_entries: *matrix_entries,
                identity: true,
            },
            Self::Hsv { kind, .. } => match *kind {
                HsvKind::Expansion {
                    low_kink,
                    high_kink,
                } => expansion_from_extrema(low_kink, high_kink),
                HsvKind::Shadow { intensity } => shadow_detail_transformation(intensity),
                HsvKind::Highlight { intensity } => highlight_detail_transformation(intensity),
            },
        }
    }

    fn compose_with(&mut self, other: &PixelTransformation) {
        match (self, other) {
            (
                Self::Rgb {
                    matrix_entries,
                    identity,
                },
                Self::Rgb {
                    matrix_entries: t,
                    identity: other_identity,
                },
            ) => {
                let m = *matrix_entries;
                let mut result_matrix_entries = [0.0f32; 16];
                // Unrolled in the Vala source; same summation order.
                for r in 0..4 {
                    for c in 0..4 {
                        result_matrix_entries[r * 4 + c] = (t[r * 4] * m[c])
                            + (t[r * 4 + 1] * m[4 + c])
                            + (t[r * 4 + 2] * m[8 + c])
                            + (t[r * 4 + 3] * m[12 + c]);
                    }
                }
                *matrix_entries = result_matrix_entries;
                *identity = *identity && *other_identity;
            }
            (
                Self::Hsv { remap_table, .. },
                Self::Hsv {
                    remap_table: other_table,
                    ..
                },
            ) => {
                for i in 0..256 {
                    let idx = (remap_table[i] * 255.0f32) as i32;
                    remap_table[i] = vala_clamp(other_table[idx as usize], 0.0f32, 1.0f32);
                }
            }
            _ => panic!("compose_with: wrong composition mode"),
        }
    }

    /// `rgb_transformation_real_transform_pixel_rgb`.
    fn transform_pixel_rgb(&self, p: &RgbAnalyticPixel) -> RgbAnalyticPixel {
        match self {
            Self::Rgb { matrix_entries, .. } => {
                let m = matrix_entries;
                RgbAnalyticPixel {
                    red: c_clamp!(
                        p.red * m[0] + p.green * m[1] + p.blue * m[2] + m[3],
                        0.0f32,
                        1.0f32
                    ),
                    green: c_clamp!(
                        p.red * m[4] + p.green * m[5] + p.blue * m[6] + m[7],
                        0.0f32,
                        1.0f32
                    ),
                    blue: c_clamp!(
                        p.red * m[8] + p.green * m[9] + p.blue * m[10] + m[11],
                        0.0f32,
                        1.0f32
                    ),
                }
            }
            Self::Hsv { .. } => unreachable!("HSV transformations are applied in HSV"),
        }
    }

    /// `hsv_transformation_real_transform_pixel_hsv`.
    fn transform_pixel_hsv(&self, pixel: &HsvAnalyticPixel) -> HsvAnalyticPixel {
        match self {
            Self::Hsv { remap_table, .. } => HsvAnalyticPixel {
                hue: pixel.hue,
                saturation: pixel.saturation,
                light_value: c_clamp!(
                    remap_table[(pixel.light_value * 255.0f32) as i32 as usize],
                    0.0f32,
                    1.0f32
                ),
            },
            Self::Rgb { .. } => unreachable!("RGB transformations are applied in RGB"),
        }
    }
}

/// `PixelTransformationBundle.load` + `generate_transformer`: the transformations in
/// `Gee.HashMap<int, …>` iteration order, i.e. `PixelTransformationType` order.
pub fn generate_transformer(adj: &Adjustments) -> PixelTransformer {
    let transformations = vec![
        expansion_from_extrema(
            i32::from(adj.expansion.black),
            i32::from(adj.expansion.white),
        ), // TONE_EXPANSION = 0
        shadow_detail_transformation(adj.shadows), // SHADOWS = 1
        highlight_detail_transformation(adj.highlights), // HIGHLIGHTS = 2
        temperature_transformation(adj.temperature), // TEMPERATURE = 3
        tint_transformation(adj.tint),             // TINT = 4
        saturation_transformation(adj.saturation), // SATURATION = 5
        exposure_transformation(adj.exposure),     // EXPOSURE = 6
        contrast_transformation(adj.contrast),     // CONTRAST = 7
    ];
    PixelTransformer {
        transformations,
        optimized_transformations: Vec::new(),
    }
}

/// `PixelTransformer`.
pub struct PixelTransformer {
    transformations: Vec<PixelTransformation>,
    optimized_transformations: Vec<PixelTransformation>,
}

impl PixelTransformer {
    fn build_optimized_transformations(&mut self) {
        self.optimized_transformations.clear();
        let mut pre_trans: Option<usize> = None;
        for i in 0..self.transformations.len() {
            let trans = &self.transformations[i];
            if trans.is_identity() {
                continue;
            }
            let this_trans = trans.copy();
            if let Some(pre) = pre_trans
                && this_trans.get_composition_mode()
                    == self.optimized_transformations[pre].get_composition_mode()
            {
                self.optimized_transformations[pre].compose_with(&this_trans);
            } else {
                self.optimized_transformations.push(this_trans);
                pre_trans = Some(self.optimized_transformations.len() - 1);
            }
        }
    }

    /// `_pixel_transformer_apply_transformations`.
    fn apply_transformations(&self, p: &RgbAnalyticPixel) -> RgbAnalyticPixel {
        let mut current_format = PixelFormat::Rgb;
        let mut p_rgb = *p;
        let mut p_hsv = HsvAnalyticPixel {
            hue: 0.0,
            saturation: 0.0,
            light_value: 0.0,
        };
        for trans in &self.optimized_transformations {
            if trans.get_preferred_format() == PixelFormat::Rgb {
                if current_format == PixelFormat::Hsv {
                    p_rgb = hsv_analytic_pixel_to_rgb(&p_hsv);
                    current_format = PixelFormat::Rgb;
                }
                p_rgb = trans.transform_pixel_rgb(&p_rgb);
            } else {
                if current_format == PixelFormat::Rgb {
                    p_hsv = hsv_analytic_pixel_init_from_rgb(&p_rgb);
                    current_format = PixelFormat::Hsv;
                }
                p_hsv = trans.transform_pixel_hsv(&p_hsv);
            }
        }
        if current_format == PixelFormat::Hsv {
            p_rgb = hsv_analytic_pixel_to_rgb(&p_hsv);
        }
        p_rgb
    }

    /// `transform_pixbuf` → `pixel_transformer_apply_transformation` for every row.
    pub fn transform_pixbuf(&mut self, pixbuf: &mut RgbImage) {
        self.build_optimized_transformations();
        for px in pixbuf.pixels_mut() {
            let current_pixel = RgbAnalyticPixel {
                red: rgb_lookup_table(usize::from(px[0])),
                green: rgb_lookup_table(usize::from(px[1])),
                blue: rgb_lookup_table(usize::from(px[2])),
            };
            let transformed_pixel = self.apply_transformations(&current_pixel);
            px[0] = (transformed_pixel.red * 255.0f32) as u8;
            px[1] = (transformed_pixel.green * 255.0f32) as u8;
            px[2] = (transformed_pixel.blue * 255.0f32) as u8;
        }
    }
}

/// `IntensityHistogram`.
pub struct IntensityHistogram {
    cumulative_probabilities: [f32; 256],
}

impl IntensityHistogram {
    pub fn new(pixbuf: &RgbImage) -> Self {
        let mut counts = [0i32; 256];
        let mut probabilities = [0.0f32; 256];
        let mut cumulative_probabilities = [0.0f32; 256];
        for px in pixbuf.pixels() {
            let pix_rgb = RgbAnalyticPixel {
                red: rgb_lookup_table(usize::from(px[0])),
                green: rgb_lookup_table(usize::from(px[1])),
                blue: rgb_lookup_table(usize::from(px[2])),
            };
            let pix_hsi = hsv_analytic_pixel_init_from_rgb(&pix_rgb);
            let quantized_light_value = (pix_hsi.light_value * 255.0f32) as i32;
            counts[quantized_light_value as usize] += 1;
        }
        let pixel_count = (pixbuf.width() * pixbuf.height()) as i32 as f32;
        let mut accumulator = 0.0f32;
        for i in 0..256 {
            probabilities[i] = (counts[i] as f32) / pixel_count;
            accumulator += probabilities[i];
            cumulative_probabilities[i] = accumulator;
        }
        Self {
            cumulative_probabilities,
        }
    }

    pub fn get_cumulative_probability(&self, level: i32) -> f32 {
        let level = level.clamp(0, 255);
        self.cumulative_probabilities[level as usize]
    }
}

/// `AutoEnhance.create_auto_enhance_adjustments`, returning `(expansion low, high,
/// shadows)` (every other adjustment is reset to 0 by Shotwell).
pub fn create_auto_enhance_adjustments(pixbuf: &RgbImage) -> (i32, i32, f32) {
    const SHADOW_DETECT_MIN_INTENSITY: i32 = 8;
    const SHADOW_DETECT_MAX_INTENSITY: i32 = 100;
    const SHADOW_DETECT_INTENSITY_RANGE: i32 =
        SHADOW_DETECT_MAX_INTENSITY - SHADOW_DETECT_MIN_INTENSITY;
    const SHADOW_MODE_HIGH_DISCARD_MASS: f32 = 0.02f32;
    const SHADOW_AGGRESSIVENESS_MUL: f32 = 0.4f32;
    const EMPIRICAL_DARK: i32 = 30;

    let analysis_histogram = IntensityHistogram::new(pixbuf);
    let pct_in_range = 100.0f32
        * (analysis_histogram.get_cumulative_probability(SHADOW_DETECT_MAX_INTENSITY)
            - analysis_histogram.get_cumulative_probability(SHADOW_DETECT_MIN_INTENSITY));
    let shadow_range_mean_prob_val = (analysis_histogram
        .get_cumulative_probability(SHADOW_DETECT_MIN_INTENSITY)
        + analysis_histogram.get_cumulative_probability(SHADOW_DETECT_MAX_INTENSITY))
        * 0.5f32;
    let mut shadow_mean_intensity = SHADOW_DETECT_MIN_INTENSITY;
    while shadow_mean_intensity <= SHADOW_DETECT_MAX_INTENSITY {
        if analysis_histogram.get_cumulative_probability(shadow_mean_intensity)
            >= shadow_range_mean_prob_val
        {
            break;
        }
        shadow_mean_intensity += 1;
    }

    if (pct_in_range > 40.0f32)
        || (pct_in_range > 20.0f32) && (shadow_mean_intensity < EMPIRICAL_DARK)
    {
        let mut shadow_trans_effect_size = (((SHADOW_DETECT_MAX_INTENSITY as f32)
            - (shadow_mean_intensity as f32))
            / (SHADOW_DETECT_INTENSITY_RANGE as f32))
            * 32.0f32;
        shadow_trans_effect_size *= SHADOW_AGGRESSIVENESS_MUL;

        let mut discard_point = 255;
        while discard_point > -1 {
            if (1.0f32 - analysis_histogram.get_cumulative_probability(discard_point))
                > SHADOW_MODE_HIGH_DISCARD_MASS
            {
                break;
            }
            discard_point -= 1;
        }
        match expansion_from_extrema(0, discard_point) {
            PixelTransformation::Hsv {
                kind:
                    HsvKind::Expansion {
                        low_kink,
                        high_kink,
                    },
                ..
            } => (low_kink, high_kink, shadow_trans_effect_size),
            _ => unreachable!(),
        }
    } else {
        match expansion_from_histogram(&analysis_histogram) {
            PixelTransformation::Hsv {
                kind:
                    HsvKind::Expansion {
                        low_kink,
                        high_kink,
                    },
                ..
            } => (low_kink, high_kink, 0.0),
            _ => unreachable!(),
        }
    }
}

// ---------------------------------------------------------------------------------
// Photo.vala
// ---------------------------------------------------------------------------------

/// `Photo.red_reduce_pixel`.
fn red_reduce_pixel(pixbuf: &mut RgbImage, x: i32, y: i32) {
    if (x >= 0) && (y >= 0) && (x < pixbuf.width() as i32) && (y < pixbuf.height() as i32) {
        let p = pixbuf.get_pixel_mut(x as u32, y as u32);
        let g = p[1];
        let b = p[2];
        let r = ((i32::from(g) + i32::from(b)) / 2) as u8;
        p[0] = r;
    }
}

/// `Photo.do_redeye` for one `RedeyeInstance { center, radius }`.
pub fn do_redeye(pixbuf: &mut RgbImage, center: (i32, i32), radius: i32) {
    let r = radius as f64;
    let mut x_insets_first_quadrant = vec![0i32; (radius + 1) as usize];

    let mut i = 0usize;
    let mut y = r;
    while y >= 0.0 {
        let theta = (y / r).asin();
        let x = ((r * theta.cos()) + 0.5) as i32;
        x_insets_first_quadrant[i] = radius - x;
        i += 1;
        y -= 1.0;
    }

    let x_bounds_min = center.0 - radius;
    let x_bounds_max = center.0 + radius;
    let mut ymin = center.1 - radius;
    ymin = if ymin < 0 { 0 } else { ymin };
    let mut ymax = center.1;
    ymax = if ymax > (pixbuf.height() as i32 - 1) {
        pixbuf.height() as i32 - 1
    } else {
        ymax
    };

    let mut inset_index = 0usize;
    for y_it in ymin..=ymax {
        let mut xmin = x_bounds_min + x_insets_first_quadrant[inset_index];
        xmin = if xmin < 0 { 0 } else { xmin };
        let mut xmax = x_bounds_max - x_insets_first_quadrant[inset_index];
        xmax = if xmax > (pixbuf.width() as i32 - 1) {
            pixbuf.width() as i32 - 1
        } else {
            xmax
        };
        for x_it in xmin..=xmax {
            red_reduce_pixel(pixbuf, x_it, y_it);
        }
        inset_index += 1;
    }

    let ymin = center.1;
    let ymax = center.1 + radius;
    let mut inset_index = x_insets_first_quadrant.len() as i64 - 1;
    for y_it in ymin..=ymax {
        let mut xmin = x_bounds_min + x_insets_first_quadrant[inset_index as usize];
        xmin = if xmin < 0 { 0 } else { xmin };
        let mut xmax = x_bounds_max - x_insets_first_quadrant[inset_index as usize];
        xmax = if xmax > (pixbuf.width() as i32 - 1) {
            pixbuf.width() as i32 - 1
        } else {
            xmax
        };
        for x_it in xmin..=xmax {
            red_reduce_pixel(pixbuf, x_it, y_it);
        }
        inset_index -= 1;
    }
}

/// The crop clamp of `Photo.get_pixbuf_with_options` followed by
/// `Gdk.Pixbuf.subpixbuf` (inclusive `Box` bounds).
pub fn crop(pixbuf: &RgbImage, left: i32, top: i32, right: i32, bottom: i32) -> RgbImage {
    let w = pixbuf.width() as i32;
    let h = pixbuf.height() as i32;
    // Vala int.clamp(low, high): x > high ? high : (x < low ? low : x).
    let clamp = |x: i32, lo: i32, hi: i32| {
        if x > hi {
            hi
        } else if x < lo {
            lo
        } else {
            x
        }
    };
    let left = clamp(left, 0, w - 2);
    let top = clamp(top, 0, h - 2);
    let right = clamp(right, left + 1, w - 1);
    let bottom = clamp(bottom, top + 1, h - 1);
    image::imageops::crop_imm(
        pixbuf,
        left as u32,
        top as u32,
        (right - left + 1) as u32,
        (bottom - top + 1) as u32,
    )
    .to_image()
}
