//! Edit rendering through the public API: pipeline order, crop ∘ orientation, framing
//! at reduced sizes, robustness and speed. Per-operation equivalence with Shotwell is
//! tested next to the implementation (`src/render/tests.rs` and the module tests).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::{Duration, Instant};

use gallery_media::color::ColorOutcome;
use gallery_media::decode::{Decoded, SourceKind};
use gallery_media::render::{self, RenderOptions};
use gallery_media::resize;
use gallery_types::edits::{Adjustments, CropBox, Dimensions, Edits, RedEye, ToneExpansion};
use gallery_types::media::Orientation;
use image::{Rgb, RgbImage};

fn decoded(image: RgbImage) -> Decoded {
    Decoded {
        image,
        orientation: Orientation::TopLeft,
        source: SourceKind::Image,
        color: ColorOutcome::NoProfile,
    }
}

/// A smooth but non-symmetric test picture.
fn picture(w: u32, h: u32) -> RgbImage {
    RgbImage::from_fn(w, h, |x, y| {
        let fx = x as f32 / w as f32;
        let fy = y as f32 / h as f32;
        Rgb([
            (255.0 * fx) as u8,
            (255.0 * fy) as u8,
            (128.0 + 100.0 * ((fx * 7.0).sin() * (fy * 5.0).cos())) as u8,
        ])
    })
}

fn basis(img: &RgbImage) -> Option<Dimensions> {
    Some(Dimensions {
        width: img.width(),
        height: img.height(),
    })
}

/// Where Shotwell's `Orientation.rotate_box` puts an unrotated inclusive box: its
/// corners mapped through the display transform of `o` on a `w × h` master.
fn rotate_box(o: Orientation, w: u32, h: u32, c: CropBox) -> CropBox {
    let map = |x: u32, y: u32| -> (u32, u32) {
        let (mirrored, turns) = o.decompose();
        let (mut x, mut y, mut cw, mut ch) = (x, y, w, h);
        if mirrored {
            x = cw - 1 - x;
        }
        for _ in 0..turns {
            // 90° clockwise: (x, y) → (ch - 1 - y, x).
            (x, y) = (ch - 1 - y, x);
            (cw, ch) = (ch, cw);
        }
        (x, y)
    };
    let (ax, ay) = map(c.left, c.top);
    let (bx, by) = map(c.right, c.bottom);
    CropBox {
        left: ax.min(bx),
        top: ay.min(by),
        right: ax.max(bx),
        bottom: ay.max(by),
    }
}

#[test]
fn crop_then_orientation_equals_orientation_then_rotated_crop() {
    let img = picture(37, 23);
    let crop = CropBox {
        left: 3,
        top: 5,
        right: 30,
        bottom: 17,
    };
    for o in Orientation::ALL {
        let e = Edits {
            basis: basis(&img),
            crop: Some(crop),
            orientation: Some(o),
            ..Edits::default()
        };
        let got = render::render(decoded(img.clone()), Some(&e))
            .unwrap()
            .image;
        let oriented = render::apply_orientation(img.clone(), o);
        let b = rotate_box(o, 37, 23, crop);
        let want = image::imageops::crop_imm(
            &oriented,
            b.left,
            b.top,
            b.right - b.left + 1,
            b.bottom - b.top + 1,
        )
        .to_image();
        assert_eq!(got, want, "orientation {}", o.exif());
    }
}

#[test]
fn identity_edits_are_no_ops() {
    let img = picture(40, 30);
    let docs = [
        Edits::default(),
        Edits {
            straighten_deg: Some(0.0),
            ..Edits::default()
        },
        Edits {
            adjustments: Some(Adjustments::default()),
            ..Edits::default()
        },
        Edits {
            basis: basis(&img),
            crop: Some(CropBox {
                left: 0,
                top: 0,
                right: 39,
                bottom: 29,
            }),
            ..Edits::default()
        },
    ];
    for e in docs {
        let out = render::render(decoded(img.clone()), Some(&e)).unwrap();
        assert_eq!(out.image, img, "{e:?}");
    }
}

/// Red-eye works in master coordinates before every other step: after a crop and a
/// 90° rotation the corrected pixels are where the circle maps to.
#[test]
fn redeye_runs_first_in_master_coordinates() {
    let img = RgbImage::from_pixel(40, 30, Rgb([200, 51, 100]));
    let e = Edits {
        basis: basis(&img),
        redeye: vec![RedEye {
            x: 12,
            y: 9,
            radius: 3,
        }],
        crop: Some(CropBox {
            left: 5,
            top: 4,
            right: 24,
            bottom: 19,
        }),
        orientation: Some(Orientation::RightTop),
        ..Edits::default()
    };
    let out = render::render(decoded(img), Some(&e)).unwrap().image;
    // Cropped 20 × 16, rotated: 16 × 20. Centre (12, 9) → cropped (7, 5) → rotated
    // 90° clockwise (h − 1 − y, x) = (10, 7).
    assert_eq!(out.dimensions(), (16, 20));
    assert_eq!(out.get_pixel(10, 7)[0], 75);
    assert_eq!(out.get_pixel(0, 0)[0], 200);
    let reduced = out.pixels().filter(|p| p[0] == 75).count();
    assert!((20..=40).contains(&reduced), "{reduced}");
}

fn mean_abs_diff(a: &RgbImage, b: &RgbImage) -> f64 {
    assert_eq!(a.dimensions(), b.dimensions());
    let sum: u64 = a
        .as_raw()
        .iter()
        .zip(b.as_raw())
        .map(|(x, y)| u64::from(x.abs_diff(*y)))
        .sum();
    sum as f64 / a.as_raw().len() as f64
}

fn full_edits(w: u32, h: u32) -> Edits {
    // Straighten 3.5° on w × h, then a crop inside the rotated picture.
    let canvas = Dimensions {
        width: w,
        height: h,
    }
    .straightened(3.5);
    Edits {
        basis: Some(Dimensions {
            width: w,
            height: h,
        }),
        redeye: vec![
            RedEye {
                x: (w / 3) as i32,
                y: (h / 3) as i32,
                radius: w / 50,
            },
            RedEye {
                x: (w / 2) as i32,
                y: (h / 3) as i32,
                radius: w / 60,
            },
        ],
        straighten_deg: Some(3.5),
        crop: Some(CropBox {
            left: canvas.width / 10,
            top: canvas.height / 8,
            right: canvas.width * 9 / 10,
            bottom: canvas.height * 7 / 8,
        }),
        orientation: Some(Orientation::RightTop),
        adjustments: Some(Adjustments {
            exposure: 2.0,
            contrast: 3.0,
            saturation: -4.0,
            tint: 1.0,
            temperature: -2.0,
            shadows: 8.0,
            highlights: -6.0,
            expansion: ToneExpansion {
                black: 10,
                white: 245,
            },
        }),
        ..Edits::default()
    }
}

/// A thumbnail rendered from a downscaled source (an embedded preview, or the early
/// downscale for small outputs) shows the same framing as one cut from the full
/// render: same size, nearly the same pixels.
#[test]
fn reduced_sources_show_the_same_framing() {
    let (w, h) = (1200, 800);
    let img = picture(w, h);
    let e = full_edits(w, h);
    let finish = |p: &render::Prepared, edge: u32| {
        let mut t = resize::resize_to_fit(&p.image, edge).unwrap();
        p.finish(&mut t);
        t
    };
    let full = render::prepare(decoded(img.clone()), Some(&e), RenderOptions::default()).unwrap();
    let thumb_full = finish(&full, 256);

    // Early downscale for a 256 px output.
    let opts = RenderOptions {
        max_output_edge: Some(256),
        ..RenderOptions::default()
    };
    let small = render::prepare(decoded(img.clone()), Some(&e), opts).unwrap();
    assert!(small.image.width() * 3 < full.image.width() * 2);
    assert_eq!(small.full_size, full.image.dimensions());
    let thumb_small = finish(&small, 256);
    assert_eq!(thumb_small.dimensions(), thumb_full.dimensions());
    let d = mean_abs_diff(&thumb_small, &thumb_full);
    assert!(d < 2.5, "mean difference {d}");

    // A source at 40 % of the basis (geometry scaled by source / basis).
    let preview = resize::resize_exact(&img, 480, 320).unwrap();
    let from_preview =
        render::prepare(decoded(preview), Some(&e), RenderOptions::default()).unwrap();
    let thumb_preview = finish(&from_preview, 256);
    assert_eq!(thumb_preview.dimensions(), thumb_full.dimensions());
    let d = mean_abs_diff(&thumb_preview, &thumb_full);
    assert!(d < 2.5, "mean difference {d}");

    // The 2048 preview and the 256 thumbnail agree with each other too.
    let preview_2048 = finish(&full, 2048);
    let down =
        resize::resize_exact(&preview_2048, thumb_full.width(), thumb_full.height()).unwrap();
    let d = mean_abs_diff(&down, &thumb_full);
    assert!(d < 3.0, "mean difference {d}");
}

#[test]
fn invalid_documents_are_errors_not_panics() {
    let img = picture(20, 10);
    let b = basis(&img);
    let bad = [
        Edits {
            straighten_deg: Some(f64::NAN),
            ..Edits::default()
        },
        Edits {
            straighten_deg: Some(f64::INFINITY),
            ..Edits::default()
        },
        Edits {
            straighten_deg: Some(1e300),
            ..Edits::default()
        },
        Edits {
            adjustments: Some(Adjustments {
                exposure: f32::NAN,
                ..Adjustments::default()
            }),
            ..Edits::default()
        },
        Edits {
            adjustments: Some(Adjustments {
                contrast: f32::INFINITY,
                ..Adjustments::default()
            }),
            ..Edits::default()
        },
        Edits {
            basis: b,
            crop: Some(CropBox {
                left: 0,
                top: 0,
                right: u32::MAX,
                bottom: 3,
            }),
            ..Edits::default()
        },
        Edits {
            basis: b,
            redeye: vec![RedEye {
                x: -1,
                y: 3,
                radius: 2,
            }],
            ..Edits::default()
        },
        Edits {
            version: 99,
            ..Edits::default()
        },
    ];
    for e in bad {
        assert!(
            render::render(decoded(img.clone()), Some(&e)).is_err(),
            "{e:?}"
        );
    }
}

#[test]
fn extreme_but_valid_documents_render() {
    let tiny = RgbImage::from_pixel(1, 1, Rgb([200, 51, 100]));
    let cases = [
        // A red-eye circle far larger than the image (only its centre is validated).
        Edits {
            basis: basis(&tiny),
            redeye: vec![RedEye {
                x: 0,
                y: 0,
                radius: u32::MAX,
            }],
            ..Edits::default()
        },
        // ±45° on a single pixel, with a crop of the whole canvas.
        Edits {
            basis: basis(&tiny),
            straighten_deg: Some(45.0),
            crop: Some(CropBox {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            }),
            ..Edits::default()
        },
        Edits {
            straighten_deg: Some(-45.0),
            adjustments: Some(Adjustments {
                exposure: 16.0,
                contrast: -16.0,
                saturation: 16.0,
                tint: -16.0,
                temperature: 16.0,
                shadows: 32.0,
                highlights: -32.0,
                expansion: ToneExpansion {
                    black: 254,
                    white: 255,
                },
            }),
            ..Edits::default()
        },
    ];
    for e in &cases {
        let t = Instant::now();
        let out = render::render(decoded(tiny.clone()), Some(e)).unwrap();
        assert!(out.image.width() >= 1 && out.image.height() >= 1);
        assert!(t.elapsed() < Duration::from_secs(5));
    }
    // A basis much larger than the decoded source (a small embedded preview).
    let img = picture(30, 20);
    let e = Edits {
        basis: Some(Dimensions {
            width: 6000,
            height: 4000,
        }),
        redeye: vec![RedEye {
            x: 5999,
            y: 3999,
            radius: 4_000_000,
        }],
        crop: Some(CropBox {
            left: 5990,
            top: 3990,
            right: 5999,
            bottom: 3999,
        }),
        ..Edits::default()
    };
    let out = render::render(decoded(img), Some(&e)).unwrap();
    // The 10-pixel crop scales below a pixel; Shotwell's clamp keeps 2 × 2.
    assert_eq!(out.image.dimensions(), (2, 2));
}

/// A 12-megapixel source to a 2048 px preview with every operation. Generous bound in
/// debug builds; the real budget (well under a second) is asserted in release builds.
#[test]
fn preview_with_every_operation_is_fast() {
    let (w, h) = (4000, 3000);
    let img = picture(w, h);
    let e = full_edits(w, h);
    let t = Instant::now();
    let opts = RenderOptions {
        max_output_edge: Some(2048),
        ..RenderOptions::default()
    };
    let p = render::prepare(decoded(img), Some(&e), opts).unwrap();
    let mut preview = resize::resize_to_fit(&p.image, 2048).unwrap();
    p.finish(&mut preview);
    let took = t.elapsed();
    eprintln!("2048 px preview from {w}x{h} with every operation: {took:?}");
    assert_eq!(preview.width().max(preview.height()), 2048);
    let budget = if cfg!(debug_assertions) {
        Duration::from_secs(60)
    } else {
        Duration::from_secs(1)
    };
    assert!(took < budget, "{took:?}");
}

/// When the edits move no pixels, `image` doubles as the unedited picture for face
/// crops, so it is not downscaled for small outputs.
#[test]
fn unedited_source_for_face_crops_keeps_full_resolution() {
    let img = picture(1600, 1200);
    let e = Edits {
        orientation: Some(Orientation::RightTop),
        adjustments: Some(Adjustments {
            exposure: 3.0,
            ..Adjustments::default()
        }),
        ..Edits::default()
    };
    let opts = RenderOptions {
        max_output_edge: Some(256),
        keep_unedited: true,
    };
    let p = render::prepare(decoded(img.clone()), Some(&e), opts).unwrap();
    assert!(p.unedited.is_none());
    assert_eq!(p.image.dimensions(), (1200, 1600));
    // With a crop the unedited copy is kept separately and `image` may shrink.
    let e = Edits {
        basis: basis(&img),
        crop: Some(CropBox {
            left: 0,
            top: 0,
            right: 1599,
            bottom: 1199,
        }),
        ..e
    };
    let p = render::prepare(decoded(img), Some(&e), opts).unwrap();
    assert_eq!(p.unedited.as_ref().unwrap().dimensions(), (1200, 1600));
    assert!(p.image.width() < 1200);
}

#[test]
fn edited_size_matches_the_render() {
    let (w, h) = (900, 600);
    let e = full_edits(w, h);
    let p = render::prepare(decoded(picture(w, h)), Some(&e), RenderOptions::default()).unwrap();
    let size = render::edited_size((w, h), Orientation::TopLeft, &e).unwrap();
    assert_eq!(size, p.image.dimensions());
    assert_eq!(size, p.full_size);
    let bad = Edits {
        straighten_deg: Some(f64::NAN),
        ..Edits::default()
    };
    assert!(render::edited_size((w, h), Orientation::TopLeft, &bad).is_err());
}
