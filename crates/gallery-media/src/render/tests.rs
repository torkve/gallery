//! Equivalence tests: the optimised modules against the literal transliteration in
//! [`super::shotwell_ref`], and hand-derived goldens from the Vala formulas.

use gallery_types::edits::{Adjustments, ToneExpansion};
use image::{Rgb, RgbImage};

use super::adjust::{self, ColorTransform};
use super::{enhance, redeye, shotwell_ref as sw};

/// xorshift64* — deterministic test randomness.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn byte(&mut self) -> u8 {
        (self.next() >> 56) as u8
    }
    /// A slider value: often 0, sometimes an extreme, else uniform (with fractions).
    fn slider(&mut self, lo: f32, hi: f32) -> f32 {
        match self.below(6) {
            0 | 1 => 0.0,
            2 => {
                if self.below(2) == 0 {
                    lo
                } else {
                    hi
                }
            }
            _ => lo + (hi - lo) * (self.below(1 << 20) as f32 / (1 << 20) as f32),
        }
    }
    fn image(&mut self, w: u32, h: u32) -> RgbImage {
        let mut img = RgbImage::new(w, h);
        let grey = self.below(4) == 0;
        for p in img.pixels_mut() {
            *p = if grey {
                let v = self.byte();
                Rgb([v, v, v])
            } else {
                Rgb([self.byte(), self.byte(), self.byte()])
            };
        }
        img
    }
    fn adjustments(&mut self) -> Adjustments {
        let black = self.below(4) as u8 * self.below(60) as u8;
        let white = 255 - (self.below(3) as u8 * self.below(60) as u8);
        Adjustments {
            exposure: self.slider(-16.0, 16.0),
            contrast: self.slider(-16.0, 16.0),
            saturation: self.slider(-16.0, 16.0),
            tint: self.slider(-16.0, 16.0),
            temperature: self.slider(-16.0, 16.0),
            shadows: self.slider(0.0, 32.0),
            highlights: self.slider(-32.0, 0.0),
            expansion: ToneExpansion {
                black,
                white: white.max(black + 1),
            },
        }
    }
}

fn apply(adj: &Adjustments, img: &RgbImage) -> RgbImage {
    let mut out = img.clone();
    ColorTransform::new(adj).apply(&mut out);
    out
}

fn apply_ref(adj: &Adjustments, img: &RgbImage) -> RgbImage {
    let mut out = img.clone();
    sw::generate_transformer(adj).transform_pixbuf(&mut out);
    out
}

fn single(adj: Adjustments, px: [u8; 3]) -> [u8; 3] {
    ColorTransform::new(&adj).apply_pixel(px)
}

// ---------------------------------------------------------------------------------
// Colour: optimised vs literal Shotwell
// ---------------------------------------------------------------------------------

#[test]
fn colour_matches_reference_bit_for_bit_on_random_images_and_parameters() {
    let mut rng = Rng(0x5eed_0001);
    for case in 0..400 {
        let adj = rng.adjustments();
        let img = rng.image(23, 11);
        assert_eq!(
            apply(&adj, &img),
            apply_ref(&adj, &img),
            "case {case}: {adj:?}"
        );
    }
}

#[test]
fn colour_matches_reference_on_every_rgb_cube_corner_and_edge() {
    // All 4096 colours with channels in steps of 17, under every single slider at its
    // extremes and at an odd fraction, then everything at once.
    let mut img = RgbImage::new(64, 64);
    for (i, p) in img.pixels_mut().enumerate() {
        let i = i as u32;
        *p = Rgb([
            (17 * (i % 16)) as u8,
            (17 * ((i / 16) % 16)) as u8,
            (17 * (i / 256)) as u8,
        ]);
    }
    let one = |f: fn(&mut Adjustments, f32), v: f32| {
        let mut a = Adjustments::default();
        f(&mut a, v);
        a
    };
    type Setter = fn(&mut Adjustments, f32);
    let setters: [(Setter, [f32; 3]); 7] = [
        (|a, v| a.exposure = v, [-16.0, 16.0, 3.3]),
        (|a, v| a.contrast = v, [-16.0, 16.0, -7.1]),
        (|a, v| a.saturation = v, [-16.0, 16.0, 5.9]),
        (|a, v| a.tint = v, [-16.0, 16.0, -2.2]),
        (|a, v| a.temperature = v, [-16.0, 16.0, 9.7]),
        (|a, v| a.shadows = v, [32.0, 0.5, 13.3]),
        (|a, v| a.highlights = v, [-32.0, -0.5, -21.4]),
    ];
    for (f, values) in setters {
        for v in values {
            let adj = one(f, v);
            assert_eq!(apply(&adj, &img), apply_ref(&adj, &img), "{adj:?}");
        }
    }
    let all = Adjustments {
        exposure: 2.5,
        contrast: -3.0,
        saturation: 7.0,
        tint: -1.5,
        temperature: 4.0,
        shadows: 9.0,
        highlights: -6.0,
        expansion: ToneExpansion {
            black: 12,
            white: 240,
        },
    };
    assert_eq!(apply(&all, &img), apply_ref(&all, &img));
}

#[test]
fn identity_adjustments_are_a_no_op() {
    let mut rng = Rng(7);
    let img = rng.image(40, 40);
    assert_eq!(apply(&Adjustments::default(), &img), img);
    // Shotwell's empty transformer still re-quantises every byte: also a no-op.
    assert_eq!(apply_ref(&Adjustments::default(), &img), img);
}

#[test]
fn composed_tables_and_matrices_equal_one_at_a_time_application() {
    // A composed HSV table is the second table indexed by the first (exactly what two
    // separate lookups do), and a composed matrix is the product applied later-first:
    // `M2·(M1·p)` without clamping in between.
    let t1 = adjust::expansion_table(20, 230).unwrap();
    let t2 = adjust::shadows_table(11.0).unwrap();
    let mut c = t1;
    adjust::compose_tables(&mut c, &t2);
    for i in 0..256 {
        let idx = ((t1[i] * 255.0) as i32).clamp(0, 255) as usize;
        assert_eq!(c[i], t2[idx].clamp(0.0, 1.0));
    }
    let m1 = adjust::temperature_matrix(5.0).unwrap();
    let m2 = adjust::saturation_matrix(-9.0).unwrap();
    let m3 = adjust::contrast_matrix(12.0).unwrap();
    let mut m = m1;
    adjust::compose_matrices(&mut m, &m2);
    adjust::compose_matrices(&mut m, &m3);
    let mul = |m: &[f32; 16], p: [f64; 4]| -> [f64; 4] {
        let mut r = [0.0; 4];
        for (row, v) in r.iter_mut().enumerate() {
            *v = (0..4).map(|c| f64::from(m[row * 4 + c]) * p[c]).sum();
        }
        r
    };
    let mut rng = Rng(5);
    for _ in 0..1000 {
        let p = [
            f64::from(rng.byte()) / 255.0,
            f64::from(rng.byte()) / 255.0,
            f64::from(rng.byte()) / 255.0,
            1.0,
        ];
        let seq = mul(&m3, mul(&m2, mul(&m1, p)));
        let one = mul(&m, p);
        for k in 0..4 {
            assert!((seq[k] - one[k]).abs() < 1e-5, "{seq:?} {one:?}");
        }
    }
}

#[test]
fn lookup_tables_equal_the_direct_formulas() {
    // remap_table[i] is the Vala formula evaluated at x = i / 255.
    let t = adjust::shadows_table(13.0).unwrap();
    for (i, v) in t.iter().enumerate() {
        let x = i as f64 / 255.0;
        let w = (6.0 * (x * x * x - 2.0 * x * x + x)).clamp(0.0, 1.0);
        let direct = x + w * 0.5 * (13.0 / 32.0);
        assert!((f64::from(*v) - direct).abs() < 1e-6, "{i}");
    }
    let t = adjust::highlights_table(-20.0).unwrap();
    for (i, v) in t.iter().enumerate() {
        let x = i as f64 / 255.0;
        let y = 1.0 - x;
        let w = (6.0 * (y * y * y - 2.0 * y * y + y)).clamp(0.0, 1.0);
        let direct = x - w * 0.5 * (20.0 / 32.0);
        assert!((f64::from(*v) - direct).abs() < 1e-6, "{i}");
    }
    let t = adjust::expansion_table(30, 200).unwrap();
    for (i, v) in t.iter().enumerate() {
        let direct = ((i as f64 - 30.0) / 170.0).clamp(0.0, 1.0);
        assert!((f64::from(*v) - direct).abs() < 1e-6, "{i}");
    }
}

// ---------------------------------------------------------------------------------
// Colour: hand-derived goldens
// ---------------------------------------------------------------------------------

/// Exposure: `m[0] = m[5] = m[10] = (p + 16) / 32 + 0.5`. At p = −16 the factor is 0.5:
/// 200 → 100/255 exactly (halving is exact in binary, and i/255 round-trips), 101 →
/// 50.5 → 50, 255 → 127.5 → 127.
#[test]
fn golden_exposure() {
    let adj = Adjustments {
        exposure: -16.0,
        ..Adjustments::default()
    };
    assert_eq!(single(adj, [200, 101, 255]), [100, 50, 127]);
    // p = +16: factor 1.5; 170 = 2/3 → 1.0 → 255; 255 → 1.5 → clamped.
    let adj = Adjustments {
        exposure: 16.0,
        ..Adjustments::default()
    };
    assert_eq!(single(adj, [170, 0, 255]), [255, 0, 255]);
}

/// Contrast: coefficient `1 + p/16·0.5`, offset `−(p/16·0.5)/2`. At p = 16: v' = 1.5v −
/// 0.25: 51 (0.2) → 0.05 → 12.75 → 12; 204 (0.8) → 0.95 → 242.25 → 242; 0 → −0.25 →
/// clamped to 0.
#[test]
fn golden_contrast() {
    let adj = Adjustments {
        contrast: 16.0,
        ..Adjustments::default()
    };
    assert_eq!(single(adj, [51, 204, 0]), [12, 242, 0]);
}

/// Saturation −16: `a = 0`, every entry `(1 − a) · 0.3333333f`. Because `0.3333333f`
/// is below 1/3, a grey 90 becomes 89.99999… and truncates to 89; (30, 60, 90) →
/// 59.99999… → 59 on every channel.
#[test]
fn golden_saturation() {
    let adj = Adjustments {
        saturation: -16.0,
        ..Adjustments::default()
    };
    assert_eq!(single(adj, [90, 90, 90]), [89, 89, 89]);
    assert_eq!(single(adj, [30, 60, 90]), [59, 59, 59]);
}

/// Temperature +16: `a = 0.33`; red and green offsets +0.165, blue offset −0.33.
/// Blue 255 → 0.67 → 170.85 → 170; red and green 0 → 0.165 → 42.075 → 42.
#[test]
fn golden_temperature() {
    let adj = Adjustments {
        temperature: 16.0,
        ..Adjustments::default()
    };
    assert_eq!(single(adj, [0, 0, 255]), [42, 42, 170]);
}

/// Tint +16: `a = 0.25`; green offset +0.25, red and blue −0.125.
/// (255, 0, 255) → (0.875, 0.25, 0.875) → (223.125, 63.75, 223.125) → (223, 63, 223).
#[test]
fn golden_tint() {
    let adj = Adjustments {
        tint: 16.0,
        ..Adjustments::default()
    };
    assert_eq!(single(adj, [255, 0, 255]), [223, 63, 223]);
}

/// Exposure +16 then contrast −16 compose into one matrix, `0.5·(1.5v) + 0.25 =
/// 0.75v + 0.25`, with no clamp in between: 204 (0.8) → 0.85 → 216.75 → 216 (a clamp
/// after the exposure would give 0.75 → 191); 255 → 1.0 → 255.
#[test]
fn golden_matrix_composition_has_no_intermediate_clamp() {
    let adj = Adjustments {
        exposure: 16.0,
        contrast: -16.0,
        ..Adjustments::default()
    };
    assert_eq!(single(adj, [204, 255, 0]), [216, 255, 63]);
}

/// Shadows +32: shift 0.5, `table[i] = x + 6x(1 − x)²·0.5`. Grey 85 (x = 1/3):
/// 1/3 + 4/9 = 7/9 → 198.3 → 198. (170, 85, 0) is V = 2/3, S = 1, H = 30°: V' = 2/3 +
/// 2/9 = 8/9; HSV→RGB in the first hexant with f = 0.5 gives (V', V'/2, 0) =
/// (226.7, 113.3, 0) → (226, 113, 0).
#[test]
fn golden_shadows() {
    let adj = Adjustments {
        shadows: 32.0,
        ..Adjustments::default()
    };
    assert_eq!(single(adj, [85, 85, 85]), [198, 198, 198]);
    assert_eq!(single(adj, [170, 85, 0]), [226, 113, 0]);
}

/// Highlights −32: `table[i] = x − 6(1 − x)x²·0.5`. Grey 170 (x = 2/3): 2/3 − 4/9 =
/// 2/9 → 56.7 → 56. Black and white are fixed points.
#[test]
fn golden_highlights() {
    let adj = Adjustments {
        highlights: -32.0,
        ..Adjustments::default()
    };
    assert_eq!(single(adj, [170, 170, 170]), [56, 56, 56]);
    assert_eq!(single(adj, [0, 0, 0]), [0, 0, 0]);
    assert_eq!(single(adj, [255, 255, 255]), [255, 255, 255]);
}

/// Expansion {51, 204}: slope 1/0.6, intercept −1/3: 127 → 0.4980·1.6667 − 0.3333 =
/// 0.4967 → 126.7 → 126; ≤ 51 → 0; ≥ 204 → 255.
#[test]
fn golden_expansion() {
    let adj = Adjustments {
        expansion: ToneExpansion {
            black: 51,
            white: 204,
        },
        ..Adjustments::default()
    };
    assert_eq!(single(adj, [127, 127, 127]), [126, 126, 126]);
    assert_eq!(single(adj, [40, 40, 40]), [0, 0, 0]);
    assert_eq!(single(adj, [220, 220, 220]), [255, 255, 255]);
}

// ---------------------------------------------------------------------------------
// Red-eye
// ---------------------------------------------------------------------------------

fn redeye_ref(img: &RgbImage, circles: &[(i32, i32, i32)]) -> RgbImage {
    let mut out = img.clone();
    for &(x, y, r) in circles {
        sw::do_redeye(&mut out, (x, y), r);
    }
    out
}

fn redeye_opt(img: &RgbImage, circles: &[(i32, i32, i32)]) -> RgbImage {
    let mut out = img.clone();
    let c: Vec<redeye::Circle> = circles
        .iter()
        .map(|&(x, y, r)| redeye::Circle {
            cx: i64::from(x),
            cy: i64::from(y),
            r: i64::from(r),
        })
        .collect();
    redeye::apply(&mut out, &c);
    out
}

#[test]
fn redeye_matches_reference_on_random_circles() {
    let mut rng = Rng(0xe1e);
    for case in 0..300 {
        let (w, h) = (1 + rng.below(40) as u32, 1 + rng.below(40) as u32);
        let img = rng.image(w, h);
        let n = 1 + rng.below(4) as usize;
        let circles: Vec<(i32, i32, i32)> = (0..n)
            .map(|_| {
                (
                    rng.below(u64::from(w) + 10) as i32,
                    rng.below(u64::from(h) + 10) as i32,
                    1 + rng.below(30) as i32,
                )
            })
            .collect();
        assert_eq!(
            redeye_opt(&img, &circles),
            redeye_ref(&img, &circles),
            "case {case}: {w}x{h} {circles:?}"
        );
    }
}

/// Radius 2: insets `2 − (int)(2·cos(asin((2 − k)/2)) + 0.5)` = 2, 0, 0 for k = 0, 1, 2,
/// so around (3, 3) the extent is (3, 1), rows 2…4 × columns 1…5, and (3, 5); every
/// reached red becomes (G + B) / 2 = (51 + 100) / 2 = 75.
#[test]
fn golden_redeye_shape() {
    let img = RgbImage::from_pixel(7, 7, Rgb([200, 51, 100]));
    let out = redeye_opt(&img, &[(3, 3, 2)]);
    for y in 0..7 {
        for x in 0..7 {
            let inside =
                (x == 3 && (y == 1 || y == 5)) || ((2..=4).contains(&y) && (1..=5).contains(&x));
            let want = if inside { 75 } else { 200 };
            assert_eq!(out.get_pixel(x, y)[0], want, "({x}, {y})");
            assert_eq!(&out.get_pixel(x, y).0[1..], &[51, 100]);
        }
    }
}

/// Shotwell's top-edge quirk: for (3, 1) with radius 2 the upper half starts at row 0
/// with inset index 0 (the circle's top cap), so row 0 has only column 3 although the
/// true circle covers columns 1…5 there.
#[test]
fn golden_redeye_top_edge_quirk() {
    let img = RgbImage::from_pixel(7, 5, Rgb([200, 51, 100]));
    let out = redeye_opt(&img, &[(3, 1, 2)]);
    let row = |y: u32| (0..7).map(|x| out.get_pixel(x, y)[0]).collect::<Vec<_>>();
    assert_eq!(row(0), [200, 200, 200, 75, 200, 200, 200]);
    assert_eq!(row(1), [200, 75, 75, 75, 75, 75, 200]);
    assert_eq!(row(2), [200, 75, 75, 75, 75, 75, 200]);
    assert_eq!(row(3), [200, 200, 200, 75, 200, 200, 200]);
    assert_eq!(row(4), [200; 7]);
}

#[test]
fn redeye_is_bounded_for_absurd_circles() {
    let img = RgbImage::from_pixel(64, 48, Rgb([200, 51, 100]));
    let t = std::time::Instant::now();
    let out = redeye_opt(
        &img,
        &[(i32::MAX, 10, i32::MAX), (-50, -50, 10), (32, 24, i32::MAX)],
    );
    assert!(t.elapsed().as_secs() < 5);
    // The huge circle around (32, 24) reaches the whole image except where Shotwell's
    // top-cap quirk narrows the first rows.
    assert_eq!(out.get_pixel(32, 24)[0], 75);
    assert_eq!(out.get_pixel(63, 47)[0], 75);
}

// ---------------------------------------------------------------------------------
// Crop clamp
// ---------------------------------------------------------------------------------

#[test]
fn crop_clamp_matches_reference() {
    use super::Geometry;
    use gallery_types::edits::{CropBox, Dimensions, Edits};
    let mut rng = Rng(42);
    for _ in 0..300 {
        let (w, h) = (2 + rng.below(30) as u32, 2 + rng.below(30) as u32);
        let img = rng.image(w, h);
        let l = rng.below(u64::from(w) + 5) as u32;
        let t = rng.below(u64::from(h) + 5) as u32;
        let r = l + rng.below(u64::from(w)) as u32;
        let b = t + rng.below(u64::from(h)) as u32;
        let e = Edits {
            basis: Some(Dimensions {
                width: w,
                height: h,
            }),
            crop: Some(CropBox {
                left: l,
                top: t,
                right: r,
                bottom: b,
            }),
            ..Edits::default()
        };
        let geo = Geometry::new(
            e.basis.unwrap_or(Dimensions {
                width: w,
                height: h,
            }),
            &e,
        );
        let got = geo.straighten_and_crop(img.clone()).unwrap();
        let want = sw::crop(&img, l as i32, t as i32, r as i32, b as i32);
        assert_eq!(got, want, "{w}x{h} {l},{t},{r},{b}");
    }
}

// ---------------------------------------------------------------------------------
// Auto-enhance
// ---------------------------------------------------------------------------------

fn kinks(a: &Adjustments) -> (i32, i32, f32) {
    (
        i32::from(a.expansion.black),
        i32::from(a.expansion.white),
        a.shadows,
    )
}

#[test]
fn enhance_matches_reference_on_random_histograms() {
    let mut rng = Rng(0xe7);
    for case in 0..300 {
        let (w, h) = (1 + rng.below(50) as u32, 1 + rng.below(50) as u32);
        // Skewed images so both branches (shadow lift and plain expansion) occur.
        let scale = 1 + rng.below(4) as u32;
        let mut img = rng.image(w, h);
        for p in img.pixels_mut() {
            for c in p.0.iter_mut() {
                *c = (u32::from(*c) / scale) as u8;
            }
        }
        let (rl, rh, rs) = sw::create_auto_enhance_adjustments(&img);
        let got = enhance::enhance_analysed(&img);
        if rh > rl {
            assert_eq!(kinks(&got), (rl, rh, rs), "case {case}");
        } else {
            // Degenerate kinks are re-expressed with the same remap table.
            assert_eq!(got.shadows, rs);
            assert_eq!(
                adjust::expansion_table(
                    i32::from(got.expansion.black),
                    i32::from(got.expansion.white)
                ),
                Some(adjust::remap_table_for_kinks(rl, rh))
            );
        }
        assert_eq!(
            (
                got.exposure,
                got.contrast,
                got.saturation,
                got.tint,
                got.temperature,
                got.highlights
            ),
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
        );
    }
}

/// 100 pixels: 60 at level 50, 40 at level 200. Levels 8…100 hold 60 % (> 40 %), so
/// Shotwell lifts the shadows. The cumulative probability reaches the range mean
/// ((0 + 0.6) / 2 = 0.3) at level 50, so shadows = 0.4 · 32 · (100 − 50) / 92 =
/// 6.9565…; the white point is the highest level with more than 2 % above it: 199.
#[test]
fn golden_enhance_shadow_branch() {
    let mut img = RgbImage::from_pixel(10, 10, Rgb([50, 20, 10]));
    for (i, p) in img.pixels_mut().enumerate() {
        if i >= 60 {
            *p = Rgb([10, 200, 30]);
        }
    }
    let a = enhance::enhance_analysed(&img);
    assert_eq!((a.expansion.black, a.expansion.white), (0, 199));
    assert!(
        (a.shadows - 0.4 * 32.0 * 50.0 / 92.0).abs() < 1e-5,
        "{}",
        a.shadows
    );
}

/// 128 pixels, one at each level 110…237 (probabilities k/128 are exact in `f32`):
/// nothing in 8…100, so plain expansion. The low kink is the first level whose
/// cumulative probability reaches 0.02 (3/128: level 112); the high kink is the last
/// whose cumulative probability is at most 0.98 (125/128: level 234).
#[test]
fn golden_enhance_expansion_branch() {
    let mut img = RgbImage::new(16, 8);
    for (i, p) in img.pixels_mut().enumerate() {
        *p = Rgb([0, (110 + i) as u8, 0]);
    }
    let a = enhance::enhance_analysed(&img);
    assert_eq!(
        (a.expansion.black, a.expansion.white, a.shadows),
        (112, 234, 0.0)
    );
}

// ---------------------------------------------------------------------------------
// Straighten memory bound
// ---------------------------------------------------------------------------------

#[test]
fn straightened_window_never_exceeds_the_source_area() {
    use super::{Geometry, MIN_AREA_BOUND};
    use gallery_types::edits::{Dimensions, Edits};
    let mut rng = Rng(0xa4ea);
    for case in 0..3000 {
        // Mostly skinny or small images, where rounding matters most.
        let w = 1 + rng.below(if case % 3 == 0 { 8 } else { 3000 }) as u32;
        let h = 1 + rng.below(if case % 3 == 1 { 8 } else { 3000 }) as u32;
        let angle = (rng.below(90_001) as f64 / 1000.0) - 45.0;
        let e = Edits {
            straighten_deg: Some(angle),
            ..Edits::default()
        };
        let geo = Geometry::new(
            Dimensions {
                width: w,
                height: h,
            },
            &e,
        );
        let n = geo.prescaled_size((w, h), None);
        let win = geo.window(n);
        let area = u64::from(win.w) * u64::from(win.h);
        let bound = (u64::from(w) * u64::from(h)).max(MIN_AREA_BOUND);
        assert!(
            area <= bound,
            "{w}x{h} at {angle}° → {n:?}: {area} > {bound}"
        );
    }
}
