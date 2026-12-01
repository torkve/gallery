//! Decoding, orientation, colour management, caps, RAW previews, HEIF, derivatives
//! and edit rendering — in process (the worker runs the same code).

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use gallery_media::Limits;
use gallery_media::decode::{self, SourceKind};
use gallery_media::derive::{self, OutputSpec, Variant};
use gallery_media::error::MediaError;
use gallery_media::fixtures::{self, ExifSpec, HeifSpec, IccSpace, RawKind};
use gallery_media::render;
use gallery_types::edits::{Adjustments, CropBox, Dimensions, Edits};
use gallery_types::faces::FaceBox;
use gallery_types::media::Orientation;
use image::{ImageFormat, RgbImage};

/// Expected display quadrants (TL, TR, BL, BR) of the stored pattern
/// red/green/blue/white under each EXIF orientation 1…8.
const DISPLAYED: [[[u8; 3]; 4]; 8] = [
    [RED, GREEN, BLUE, WHITE],
    [GREEN, RED, WHITE, BLUE],
    [WHITE, BLUE, GREEN, RED],
    [BLUE, WHITE, RED, GREEN],
    [RED, BLUE, GREEN, WHITE],
    [BLUE, RED, WHITE, GREEN],
    [WHITE, GREEN, BLUE, RED],
    [GREEN, WHITE, RED, BLUE],
];

fn decode_file(d: &Dirs, name: &str, bytes: &[u8]) -> decode::Decoded {
    let p = d.put(name, bytes);
    decode::decode_still(&p, None, &opts(&d.output, None)).unwrap()
}

#[test]
fn all_eight_exif_orientations() {
    let d = Dirs::new();
    let img = fixtures::quadrants(64, 32);
    for (i, o) in Orientation::ALL.into_iter().enumerate() {
        let spec = ExifSpec {
            orientation: u16::from(o.exif()),
            ..ExifSpec::default()
        };
        let jpeg = fixtures::jpeg_with_exif(&img, &spec);
        let dec = decode_file(&d, &format!("o{}.jpg", o.exif()), &jpeg);
        assert_eq!(dec.orientation, o);
        let out = render::render(dec, None).unwrap();
        let expected_dims = if o.swaps_dimensions() {
            (32, 64)
        } else {
            (64, 32)
        };
        assert_eq!(
            out.image.dimensions(),
            expected_dims,
            "orientation {}",
            o.exif()
        );
        assert_quadrants(
            &out.image,
            DISPLAYED[i],
            40,
            &format!("orientation {}", o.exif()),
        );
    }
}

#[test]
fn edit_orientation_replaces_the_file_orientation() {
    let d = Dirs::new();
    let img = fixtures::quadrants(64, 32);
    let spec = ExifSpec {
        orientation: 6,
        ..ExifSpec::default()
    };
    let dec = decode_file(&d, "a.jpg", &fixtures::jpeg_with_exif(&img, &spec));
    let edits = Edits {
        orientation: Some(Orientation::BottomRight),
        ..Edits::default()
    };
    let out = render::render(dec, Some(&edits)).unwrap();
    assert_eq!(out.orientation, Orientation::BottomRight);
    assert_eq!(out.image.dimensions(), (64, 32));
    assert_quadrants(&out.image, DISPLAYED[2], 40, "edit orientation 3");
}

#[test]
fn every_edit_operation_is_rendered() {
    let d = Dirs::new();
    let img = fixtures::quadrants(64, 32);
    let dec = decode_file(&d, "a.png", &fixtures::png(&img));
    let edits = Edits {
        basis: Some(Dimensions {
            width: 64,
            height: 32,
        }),
        // On the 65 × 34 straightened canvas: inside the red top-left quadrant.
        crop: Some(CropBox {
            left: 6,
            top: 5,
            right: 25,
            bottom: 12,
        }),
        straighten_deg: Some(2.0),
        adjustments: Some(Adjustments {
            exposure: 1.0,
            ..Adjustments::default()
        }),
        orientation: Some(Orientation::TopRight),
        ..Edits::default()
    };
    let out = render::render(dec, Some(&edits)).unwrap();
    // Cropped to 20 × 8, mirrored, red brightened by exposure +1 (factor 1.03125, so
    // 255 stays 255) — the PNG is lossless, so the red is exact away from edges.
    assert_eq!(out.orientation, Orientation::TopRight);
    assert_eq!(out.image.dimensions(), (20, 8));
    for p in out.image.pixels() {
        assert!(near(*p, RED, 2), "{p:?}");
    }

    // Invalid edits are a request error, not a panic.
    let bad = Edits {
        crop: Some(CropBox {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        }),
        ..Edits::default()
    };
    let dec = decode_file(&d, "b.png", &fixtures::png(&img));
    assert!(matches!(
        render::render(dec, Some(&bad)),
        Err(MediaError::Invalid(_))
    ));
}

#[test]
fn every_raster_format_decodes() {
    let d = Dirs::new();
    let img = fixtures::quadrants(48, 32);
    let spec = ExifSpec::default();
    let cases: Vec<(&str, Vec<u8>, i32)> = vec![
        ("a.jpg", fixtures::jpeg(&img, 95), 40),
        ("a.png", fixtures::png(&img), 0),
        ("a.tif", fixtures::tiff(&img), 0),
        ("a.bmp", fixtures::encode(&img, ImageFormat::Bmp), 0),
        ("a.gif", fixtures::encode(&img, ImageFormat::Gif), 8),
        ("a.webp", fixtures::webp_with_exif(&img, &spec), 0),
    ];
    for (name, bytes, tol) in cases {
        let dec = decode_file(&d, name, &bytes);
        assert_eq!(dec.source, SourceKind::Image, "{name}");
        assert_eq!(dec.image.dimensions(), (48, 32), "{name}");
        assert_quadrants(&dec.image, DISPLAYED[0], tol, name);
    }
}

#[test]
fn every_raw_flavour_uses_its_largest_embedded_preview() {
    let d = Dirs::new();
    let img = fixtures::quadrants(64, 48);
    for (kind, ext) in [
        (RawKind::Nef, "nef"),
        (RawKind::Rw2, "rw2"),
        (RawKind::Cr2, "cr2"),
        (RawKind::Arw, "arw"),
        (RawKind::Dng, "dng"),
        (RawKind::Orf, "orf"),
    ] {
        let spec = ExifSpec {
            orientation: 3,
            ..ExifSpec::default()
        };
        let raw = fixtures::raw_file(kind, &img, &spec);
        let dec = decode_file(&d, &format!("a.{ext}"), &raw);
        assert_eq!(dec.source, SourceKind::RawPreview, "{ext}");
        // The full-size preview, not the quarter-size thumbnail or the decoy raw strip.
        assert_eq!(dec.image.dimensions(), (64, 48), "{ext}");
        assert_eq!(dec.orientation, Orientation::BottomRight, "{ext}");
        let out = render::render(dec, None).unwrap();
        assert_quadrants(&out.image, DISPLAYED[2], 40, ext);
    }
}

#[test]
fn raw_development_takes_precedence() {
    let d = Dirs::new();
    let raw = fixtures::raw_file(
        RawKind::Nef,
        &fixtures::quadrants(64, 48),
        &ExifSpec {
            orientation: 6,
            ..ExifSpec::default()
        },
    );
    let master = d.put("a.nef", &raw);
    // A development without its own orientation inherits the master's.
    let dev_img = RgbImage::from_pixel(80, 40, image::Rgb([10, 200, 10]));
    let dev = d.put("a_dev.png", &fixtures::png(&dev_img));
    let dec = decode::decode_still(&master, Some(&dev), &opts(&d.output, None)).unwrap();
    assert_eq!(dec.source, SourceKind::Development);
    assert_eq!(dec.image.dimensions(), (80, 40));
    assert_eq!(dec.orientation, Orientation::RightTop);
    // A development with its own EXIF orientation keeps it.
    let dev2 = d.put(
        "a_dev2.jpg",
        &fixtures::jpeg_with_exif(
            &dev_img,
            &ExifSpec {
                orientation: 1,
                ..ExifSpec::default()
            },
        ),
    );
    let dec = decode::decode_still(&master, Some(&dev2), &opts(&d.output, None)).unwrap();
    assert_eq!(dec.orientation, Orientation::TopLeft);
}

#[test]
fn icc_profiled_sources_are_converted_to_srgb() {
    let d = Dirs::new();
    let mid = RgbImage::from_pixel(16, 16, image::Rgb([200, 100, 50]));
    // sRGB-tagged: untouched.
    let srgb = decode_file(
        &d,
        "s.png",
        &fixtures::png_with_icc(&mid, &fixtures::icc_profile(IccSpace::Srgb)),
    );
    assert_eq!(srgb.color, gallery_media::color::ColorOutcome::AlreadySrgb);
    assert_eq!(srgb.image.get_pixel(5, 5).0, [200, 100, 50]);
    // Reference values computed independently (linearise, primaries matrix to sRGB,
    // sRGB encode): P3 (200,100,50) ≈ sRGB (215,93,31); Adobe RGB ≈ (227,100,42).
    for (space, name, expected) in [
        (IccSpace::DisplayP3, "p3", [215, 93, 31]),
        (IccSpace::AdobeRgb, "adobe", [227, 100, 42]),
    ] {
        let icc = fixtures::icc_profile(space);
        for (file, bytes, tol) in [
            (format!("{name}.png"), fixtures::png_with_icc(&mid, &icc), 4),
            (
                format!("{name}.jpg"),
                fixtures::jpeg_with_icc(&fixtures::jpeg(&mid, 98), &icc),
                7,
            ),
        ] {
            let dec = decode_file(&d, &file, &bytes);
            assert_eq!(
                dec.color,
                gallery_media::color::ColorOutcome::Converted,
                "{file}"
            );
            let px = *dec.image.get_pixel(8, 8);
            assert!(
                near(px, expected, tol),
                "{file}: {px:?}, expected ≈ {expected:?}"
            );
        }
    }
    // sRGB primaries but linear curves: not sRGB, mid grey brightens to ≈ 188.
    let grey = RgbImage::from_pixel(8, 8, image::Rgb([128, 128, 128]));
    let dec = decode_file(
        &d,
        "lin.png",
        &fixtures::png_with_icc(&grey, &fixtures::icc_profile(IccSpace::LinearSrgb)),
    );
    assert_eq!(dec.color, gallery_media::color::ColorOutcome::Converted);
    assert!(
        near(*dec.image.get_pixel(4, 4), [188, 188, 188], 3),
        "{:?}",
        dec.image.get_pixel(4, 4)
    );
    let green = RgbImage::from_pixel(16, 16, image::Rgb([0, 255, 0]));
    // A garbage profile is ignored, not an error.
    let dec = decode_file(
        &d,
        "junk.jpg",
        &fixtures::jpeg_with_icc(&fixtures::jpeg(&green, 95), b"junk"),
    );
    assert_eq!(dec.color, gallery_media::color::ColorOutcome::Ignored);
}

#[test]
fn caps_are_enforced_before_decoding() {
    let d = Dirs::new();
    let img = fixtures::quadrants(100, 100);
    let small = Limits {
        max_pixels: 99 * 100,
        max_file_bytes: 1 << 20,
    };
    for (name, bytes) in [
        ("a.jpg", fixtures::jpeg(&img, 90)),
        ("a.png", fixtures::png(&img)),
        (
            "a.webp",
            fixtures::webp_with_exif(&img, &ExifSpec::default()),
        ),
        (
            "a.nef",
            fixtures::raw_file(RawKind::Nef, &img, &ExifSpec::default()),
        ),
    ] {
        let p = d.put(name, &bytes);
        let o = decode::DecodeOptions {
            limits: small,
            ..opts(&d.output, None)
        };
        let r = decode::decode_still(&p, None, &o);
        assert!(
            matches!(r, Err(MediaError::TooManyPixels { .. })),
            "{name}: {r:?}"
        );
    }
    // A header claiming a huge image is refused without allocating it.
    let mut huge = fixtures::png(&img);
    huge[16..20].copy_from_slice(&60_000u32.to_be_bytes());
    huge[20..24].copy_from_slice(&60_000u32.to_be_bytes());
    let crc = fixtures::crc32(&huge[12..29]);
    huge[29..33].copy_from_slice(&crc.to_be_bytes());
    let p = d.put("huge.png", &huge);
    let r = decode::decode_still(&p, None, &opts(&d.output, None));
    assert!(matches!(r, Err(MediaError::TooManyPixels { .. })), "{r:?}");
    // File-size cap.
    let p = d.put("big.jpg", &fixtures::jpeg(&img, 90));
    let o = decode::DecodeOptions {
        limits: Limits {
            max_pixels: u64::MAX,
            max_file_bytes: 100,
        },
        ..opts(&d.output, None)
    };
    let r = decode::decode_still(&p, None, &o);
    assert!(matches!(r, Err(MediaError::FileTooLarge { .. })), "{r:?}");
    let r = gallery_media::metadata::read_image_metadata(&p, &o.limits);
    assert!(matches!(r, Err(MediaError::FileTooLarge { .. })), "{r:?}");
}

#[test]
fn derivative_variants_and_face_crops() {
    let d = Dirs::new();
    let img = fixtures::quadrants(1500, 1000);
    let p = d.put(
        "a.jpg",
        &fixtures::jpeg_with_exif(
            &img,
            &ExifSpec {
                orientation: 6,
                ..ExifSpec::default()
            },
        ),
    );
    let outputs = vec![
        OutputSpec {
            variant: Variant::Thumb256,
            path: d.out("t256.jpg"),
        },
        OutputSpec {
            variant: Variant::Thumb512,
            path: d.out("t512.jpg"),
        },
        OutputSpec {
            variant: Variant::Preview2048,
            path: d.out("p.jpg"),
        },
        OutputSpec {
            // The bottom-right display quadrant (green after a 90° turn).
            variant: Variant::FaceCrop {
                rect: FaceBox {
                    x: 0.5,
                    y: 0.5,
                    w: 0.5,
                    h: 0.5,
                },
                size: 128,
            },
            path: d.out("face.jpg"),
        },
        OutputSpec {
            variant: Variant::full_jpeg(None, 90),
            path: d.out("full.jpg"),
        },
    ];
    let report =
        derive::render_derivatives(&p, None, None, &outputs, &opts(&d.output, None)).unwrap();
    assert_eq!((report.width, report.height), (1000, 1500));
    let dims: Vec<(u32, u32)> = report.outputs.iter().map(|o| (o.width, o.height)).collect();
    assert_eq!(
        dims,
        vec![
            (171, 256),
            (341, 512),
            (1000, 1500),
            (85, 128),
            (1000, 1500)
        ]
    );
    for o in &report.outputs {
        let decoded = image::open(&o.path).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (o.width, o.height));
        assert_eq!(std::fs::metadata(&o.path).unwrap().len(), o.bytes);
    }
    let thumb = image::open(d.out("t256.jpg")).unwrap().to_rgb8();
    assert_quadrants(&thumb, DISPLAYED[5], 40, "thumbnail");
    let face = image::open(d.out("face.jpg")).unwrap().to_rgb8();
    assert!(near(*face.get_pixel(42, 64), GREEN, 40));

    // Outputs must not exist yet; a failure removes what this call created.
    let again = derive::render_derivatives(&p, None, None, &outputs[..1], &opts(&d.output, None));
    assert!(again.is_err());
    let partial = vec![
        OutputSpec {
            variant: Variant::Thumb256,
            path: d.out("new.jpg"),
        },
        OutputSpec {
            variant: Variant::Thumb512,
            path: d.out("t512.jpg"),
        },
    ];
    assert!(derive::render_derivatives(&p, None, None, &partial, &opts(&d.output, None)).is_err());
    assert!(!d.out("new.jpg").exists());
}

/// The EXIF of an encoded file, if it carries one.
fn exif_of(path: &std::path::Path) -> Option<exif::Exif> {
    let mut r = std::io::BufReader::new(std::fs::File::open(path).unwrap());
    exif::Reader::new().read_from_container(&mut r).ok()
}

#[test]
fn full_renders_in_every_format_with_and_without_exif() {
    use gallery_media::derive::OutputFormat;
    use gallery_media::fixtures::{Ifd, TiffBuilder, Val, tag};
    use gallery_media::metadata::exif_out::ExifFacts;

    let facts = ExifFacts {
        taken: Some("2021-07-04T13:45:10".parse().unwrap()),
        offset_min: None,
        location: Some(gallery_types::GeoPoint {
            lat: 10.5,
            lon: -20.25,
            alt: None,
        }),
    };
    let d = Dirs::new();
    // 96×64 stored, orientation 6 (displayed 64×96), with an EXIF thumbnail in IFD1.
    let spec = ExifSpec {
        orientation: 6,
        ..ExifSpec::default()
    };
    let thumb = fixtures::jpeg(&fixtures::quadrants(8, 8), 80);
    let ifd0 = fixtures::exif_ifd0(&spec).then(
        Ifd::new()
            .with(tag::COMPRESSION, Val::Short(vec![6]))
            .with(tag::JPEG_IF_OFFSET, Val::BlobOffset(thumb.clone()))
            .with(tag::JPEG_IF_LENGTH, Val::Long(vec![thumb.len() as u32])),
    );
    let mut app1 = b"Exif\0\0".to_vec();
    app1.extend(TiffBuilder::default().build(&ifd0));
    let jpeg =
        fixtures::jpeg_insert_app(&fixtures::jpeg(&fixtures::quadrants(96, 64), 90), 1, &app1);
    let src = d.put("src.jpg", &jpeg);
    let plain = d.put(
        "plain.jpg",
        &fixtures::jpeg(&fixtures::quadrants(96, 64), 90),
    );

    let formats = [
        (OutputFormat::Jpeg, &b"\xff\xd8"[..], ImageFormat::Jpeg),
        (OutputFormat::Png, &b"\x89PNG"[..], ImageFormat::Png),
        (OutputFormat::Tiff, &b"II*\0"[..], ImageFormat::Tiff),
        (OutputFormat::Bmp, &b"BM"[..], ImageFormat::Bmp),
    ];
    for (format, magic, image_format) in formats {
        for exif in [true, false] {
            let name = format!("{format:?}-{exif}.{}", format.extension());
            let outputs = [OutputSpec {
                variant: Variant::Full {
                    max_edge: None,
                    max_width: Some(32),
                    max_height: None,
                    quality: 90,
                    format,
                    exif: exif.then_some(facts),
                },
                path: d.out(&name),
            }];
            let report =
                derive::render_derivatives(&src, None, None, &outputs, &opts(&d.output, None))
                    .unwrap();
            assert_eq!(
                (report.outputs[0].width, report.outputs[0].height),
                (32, 48),
                "{name}"
            );
            let bytes = std::fs::read(d.out(&name)).unwrap();
            assert!(bytes.starts_with(magic), "{name}");
            let img = image::load_from_memory_with_format(&bytes, image_format)
                .unwrap()
                .to_rgb8();
            assert_eq!(img.dimensions(), (32, 48), "{name}");
            assert_quadrants(&img, DISPLAYED[5], 60, &name);
            let found = exif_of(&d.out(&name));
            let has_make = found
                .as_ref()
                .is_some_and(|e| e.get_field(exif::Tag::Make, exif::In::PRIMARY).is_some());
            if exif && format.carries_exif() {
                assert!(has_make, "{name}");
                let e = found.unwrap();
                let uint = |t| e.get_field(t, exif::In::PRIMARY).unwrap().value.get_uint(0);
                assert_eq!(uint(exif::Tag::Orientation), Some(1), "{name}");
                assert_eq!(uint(exif::Tag::PixelXDimension), Some(32), "{name}");
                assert_eq!(uint(exif::Tag::PixelYDimension), Some(48), "{name}");
                assert!(
                    e.get_field(exif::Tag::GPSLatitude, exif::In::PRIMARY)
                        .is_some(),
                    "{name}"
                );
                assert!(e.fields().all(|f| f.ifd_num == exif::In::PRIMARY), "{name}");
            } else {
                assert!(!has_make, "{name}");
            }
        }
    }

    // A source without EXIF gives none; so does a RAW without asking. A RAW's EXIF is
    // copied without its image-structure tags.
    let outputs = [OutputSpec {
        variant: Variant::Full {
            max_edge: Some(40),
            max_width: None,
            max_height: None,
            quality: 90,
            format: OutputFormat::Jpeg,
            exif: Some(facts),
        },
        path: d.out("plain-out.jpg"),
    }];
    derive::render_derivatives(&plain, None, None, &outputs, &opts(&d.output, None)).unwrap();
    assert!(exif_of(&d.out("plain-out.jpg")).is_none());
    let raw = d.put(
        "a.nef",
        &fixtures::raw_file(
            RawKind::Nef,
            &fixtures::quadrants(96, 64),
            &ExifSpec::default(),
        ),
    );
    let outputs = [OutputSpec {
        path: d.out("raw-out.jpg"),
        ..outputs[0].clone()
    }];
    derive::render_derivatives(&raw, None, None, &outputs, &opts(&d.output, None)).unwrap();
    let e = exif_of(&d.out("raw-out.jpg")).unwrap();
    assert!(e.get_field(exif::Tag::Model, exif::In::PRIMARY).is_some());
    for gone in [
        exif::Tag::StripOffsets,
        exif::Tag::Compression,
        exif::Tag::ImageWidth,
    ] {
        assert!(e.get_field(gone, exif::In::PRIMARY).is_none(), "{gone}");
    }
    assert!(e.fields().all(|f| f.tag.number() != 0x014a), "SubIFDs");

    // The delivered file's EXIF wins over the master's, unless the master is a RAW.
    let make_of = |out: &str| {
        exif_of(&d.out(out))
            .and_then(|e| {
                e.get_field(exif::Tag::Make, exif::In::PRIMARY)
                    .map(|f| f.display_value().to_string())
            })
            .unwrap_or_default()
    };
    let with_make = |make: &'static str| {
        fixtures::jpeg_with_exif(
            &fixtures::quadrants(96, 64),
            &ExifSpec {
                make,
                ..ExifSpec::default()
            },
        )
    };
    let master = d.put("m.jpg", &with_make("Master"));
    let dev = d.put("m-dev.jpg", &with_make("Dev"));
    for (input, name) in [(&master, "dev-out.jpg"), (&raw, "raw-dev-out.jpg")] {
        let outputs = [OutputSpec {
            path: d.out(name),
            ..outputs[0].clone()
        }];
        derive::render_derivatives(input, Some(&dev), None, &outputs, &opts(&d.output, None))
            .unwrap();
    }
    assert!(
        make_of("dev-out.jpg").contains("Dev"),
        "{}",
        make_of("dev-out.jpg")
    );
    assert!(
        make_of("raw-dev-out.jpg").contains("TestCam"),
        "{}",
        make_of("raw-dev-out.jpg")
    );

    // A block beyond one JPEG APP1 segment: the JPEG gets none, the PNG all of it.
    let big = fixtures::exif_ifd0(&ExifSpec::default())
        .with(tag::IMAGE_DESCRIPTION, Val::Ascii("d".repeat(40_000)));
    let big = TiffBuilder::default().build(&big.with(0x013b, Val::Ascii("a".repeat(40_000))));
    let png =
        fixtures::png_insert_chunk(&fixtures::png(&fixtures::quadrants(96, 64)), b"eXIf", &big);
    let src = d.put("big.png", &png);
    for (format, name) in [
        (OutputFormat::Jpeg, "big.jpg"),
        (OutputFormat::Png, "big-out.png"),
    ] {
        let outputs = [OutputSpec {
            variant: Variant::Full {
                max_edge: None,
                max_width: None,
                max_height: None,
                quality: 90,
                format,
                exif: Some(facts),
            },
            path: d.out(name),
        }];
        derive::render_derivatives(&src, None, None, &outputs, &opts(&d.output, None)).unwrap();
    }
    assert!(exif_of(&d.out("big.jpg")).is_none());
    let e = exif_of(&d.out("big-out.png")).unwrap();
    assert!(e.get_field(exif::Tag::Artist, exif::In::PRIMARY).is_some());
    let jpeg = image::open(d.out("big.jpg")).unwrap();
    assert_eq!(jpeg.width(), 96);
}

#[test]
fn downscaling_is_high_quality() {
    // A one-pixel checkerboard averages to mid grey under a proper filter; nearest
    // neighbour or point sampling would keep pure black/white pixels.
    let img = RgbImage::from_fn(1024, 1024, |x, y| {
        if (x + y) % 2 == 0 {
            image::Rgb([255, 255, 255])
        } else {
            image::Rgb([0, 0, 0])
        }
    });
    let out = gallery_media::resize::resize_to_fit(&img, 256).unwrap();
    assert_eq!(out.dimensions(), (256, 256));
    for p in out.pixels() {
        assert!((100..=155).contains(&p.0[0]), "{p:?}");
    }
}

#[test]
fn heic_decodes_through_the_ffmpeg_fallback() {
    if skip_without_ffmpeg("heic_decodes_through_the_ffmpeg_fallback") {
        return;
    }
    let d = Dirs::new();
    let ff = ffmpeg_config();
    let img = fixtures::quadrants(128, 96);
    // Single item, rotated by `irot` (1 = 90° anticlockwise → EXIF 8).
    let single = fixtures::heic_of(
        &img,
        1,
        1,
        HeifSpec {
            irot: Some(1),
            exif: Some(fixtures::exif_tiff(&ExifSpec::default())),
            ..HeifSpec::default()
        },
    );
    let p = d.put("a.heic", &single);
    let dec = decode::decode_still(&p, None, &opts(&d.output, Some(&ff))).unwrap();
    assert!(
        matches!(dec.source, SourceKind::HeifFfmpeg | SourceKind::HeifLibheif),
        "{:?}",
        dec.source
    );
    assert_eq!(dec.image.dimensions(), (128, 96));
    assert_eq!(dec.orientation, Orientation::LeftBottom);
    let out = render::render(dec, None).unwrap();
    assert_eq!(out.image.dimensions(), (96, 128));
    assert_quadrants(&out.image, DISPLAYED[7], 50, "heic irot");

    // A 2×2 grid whose tiles overhang the output size (cropped on assembly), with
    // limited-range BT.601 nclx.
    let img = fixtures::quadrants(118, 98);
    let grid = fixtures::heic_of(
        &img,
        2,
        2,
        HeifSpec {
            nclx: Some((1, 13, 6, false)),
            ..HeifSpec::default()
        },
    );
    let p = d.put("grid.heic", &grid);
    let dec = decode::decode_still(&p, None, &opts(&d.output, Some(&ff))).unwrap();
    assert_eq!(dec.image.dimensions(), (118, 98));
    assert_eq!(dec.orientation, Orientation::TopLeft);
    assert_quadrants(&dec.image, DISPLAYED[0], 50, "heic grid");

    // Display P3 nclx primaries without an ICC profile are converted to sRGB.
    let g = RgbImage::from_pixel(64, 64, image::Rgb([200, 100, 50]));
    let p3 = fixtures::heic_of(
        &g,
        1,
        1,
        HeifSpec {
            nclx: Some((12, 13, 6, false)),
            ..HeifSpec::default()
        },
    );
    let p = d.put("p3.heic", &p3);
    let dec = decode::decode_still(&p, None, &opts(&d.output, Some(&ff))).unwrap();
    assert_eq!(dec.color, gallery_media::color::ColorOutcome::Converted);
    // ≈ sRGB (215, 93, 31), give or take HEVC/YCbCr rounding.
    let px = *dec.image.get_pixel(32, 32);
    assert!(near(px, [215, 93, 31], 10), "{px:?}");

    // Without ffmpeg (and without a libheif HEVC decoder) the file is unsupported,
    // not a crash.
    if !gallery_media::heif::libheif_has_hevc() {
        let r = decode::decode_still(&p, None, &opts(&d.output, None));
        assert!(matches!(r, Err(MediaError::Unsupported(_))), "{r:?}");
    }
}

/// Layouts found in real phone and conformance files (package S): `imir` modes,
/// `clap`, `colr` on the tiles only, 10-bit HEVC.
#[test]
fn heic_mirror_crop_tile_colour_and_ten_bit() {
    if skip_without_ffmpeg("heic_mirror_crop_tile_colour_and_ten_bit") {
        return;
    }
    let d = Dirs::new();
    let ff = ffmpeg_config();
    let decode_render = |name: &str, bytes: &[u8]| {
        let p = d.put(name, bytes);
        let dec = decode::decode_still(&p, None, &opts(&d.output, Some(&ff))).unwrap();
        let orientation = dec.orientation;
        (orientation, render::render(dec, None).unwrap().image)
    };
    let img = fixtures::quadrants(128, 96);

    // imir mode 0 exchanges top and bottom (EXIF 4), mode 1 left and right (EXIF 2).
    for (mode, exif) in [(0u8, 4u8), (1, 2)] {
        let heic = fixtures::heic_of(
            &img,
            1,
            1,
            HeifSpec {
                imir: Some(mode),
                ..HeifSpec::default()
            },
        );
        let (o, out) = decode_render(&format!("imir{mode}.heic"), &heic);
        assert_eq!(o.exif(), exif, "imir {mode}");
        let shown = DISPLAYED[usize::from(exif) - 1];
        assert_quadrants(&out, shown, 50, &format!("imir {mode}"));
    }

    // clap: the right half only (centre 32 px right of the image centre).
    let heic = fixtures::heic_of(
        &img,
        1,
        1,
        HeifSpec {
            clap: Some((64, 96, 64, 0)),
            ..HeifSpec::default()
        },
    );
    let (_, out) = decode_render("clap-right.heic", &heic);
    assert_eq!(out.dimensions(), (64, 96));
    assert_quadrants(&out, [GREEN, GREEN, WHITE, WHITE], 50, "clap right half");

    // A centred clap on a grid, then irot 1: cropped before the rotation.
    let grid = fixtures::heic_of(
        &img,
        2,
        2,
        HeifSpec {
            clap: Some((64, 48, 0, 0)),
            irot: Some(1),
            ..HeifSpec::default()
        },
    );
    let (o, out) = decode_render("clap-grid.heic", &grid);
    assert_eq!(o, Orientation::LeftBottom);
    assert_eq!(out.dimensions(), (48, 64));
    assert_quadrants(&out, DISPLAYED[7], 50, "clap grid irot");

    // Display P3 nclx on the tiles only (older iPhones): still converted.
    let g = RgbImage::from_pixel(64, 64, image::Rgb([200, 100, 50]));
    let p3 = fixtures::heic_of(
        &g,
        2,
        2,
        HeifSpec {
            nclx: Some((12, 13, 6, false)),
            colr_on_tiles: true,
            ..HeifSpec::default()
        },
    );
    let p = d.put("p3-tiles.heic", &p3);
    let dec = decode::decode_still(&p, None, &opts(&d.output, Some(&ff))).unwrap();
    assert_eq!(dec.color, gallery_media::color::ColorOutcome::Converted);
    let px = *dec.image.get_pixel(32, 32);
    assert!(near(px, [215, 93, 31], 10), "{px:?}");

    // 10-bit HEVC (Main 10), single item and grid.
    for (rows, cols) in [(1u8, 1u8), (2, 2)] {
        let heic = fixtures::heic_of(
            &img,
            rows,
            cols,
            HeifSpec {
                ten_bit: true,
                nclx: Some((1, 13, 6, false)),
                ..HeifSpec::default()
            },
        );
        let (_, out) = decode_render(&format!("10bit-{rows}x{cols}.heic"), &heic);
        assert_eq!(out.dimensions(), (128, 96));
        assert_quadrants(&out, DISPLAYED[0], 50, "10-bit");
    }
}

#[test]
fn heif_caps_are_checked_from_the_container() {
    let d = Dirs::new();
    let heic = fixtures::heif_file(&HeifSpec {
        tiles: vec![fixtures::fake_hevc_item(20_000, 20_000)],
        width: 20_000,
        height: 20_000,
        ..HeifSpec::default()
    });
    let p = d.put("big.heic", &heic);
    let r = decode::decode_still(&p, None, &opts(&d.output, None));
    assert!(matches!(r, Err(MediaError::TooManyPixels { .. })), "{r:?}");
}

/// Every prefix of every fixture (and a few bit-flipped copies) goes through
/// metadata extraction and decoding without panicking.
#[test]
fn malformed_and_truncated_inputs_never_panic() {
    let d = Dirs::new();
    let img = fixtures::quadrants(40, 30);
    let spec = ExifSpec::default();
    let mut samples: Vec<(&str, Vec<u8>)> = vec![
        (
            "jpg",
            fixtures::jpeg_with_xmp(
                &fixtures::jpeg_with_exif(&img, &spec),
                &fixtures::sample_xmp(),
            ),
        ),
        (
            "png",
            fixtures::png_with_xmp(
                &fixtures::png_with_exif(&img, &spec),
                &fixtures::sample_xmp(),
            ),
        ),
        ("tif", fixtures::tiff(&img)),
        ("bmp", fixtures::encode(&img, ImageFormat::Bmp)),
        ("gif", fixtures::encode(&img, ImageFormat::Gif)),
        ("webp", fixtures::webp_with_exif(&img, &spec)),
        (
            "heic",
            fixtures::heif_file(&HeifSpec {
                tiles: vec![fixtures::fake_hevc_item(40, 30)],
                width: 40,
                height: 30,
                irot: Some(3),
                imir: Some(1),
                exif: Some(fixtures::exif_tiff(&spec)),
                xmp: Some(fixtures::sample_xmp()),
                ..HeifSpec::default()
            }),
        ),
    ];
    for (k, ext) in [
        (RawKind::Nef, "nef"),
        (RawKind::Rw2, "rw2"),
        (RawKind::Cr2, "cr2"),
        (RawKind::Arw, "arw"),
        (RawKind::Dng, "dng"),
        (RawKind::Orf, "orf"),
    ] {
        samples.push((ext, fixtures::raw_file(k, &img, &spec)));
    }
    let limits = Limits::default();
    let o = opts(&d.output, None);
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for (ext, full) in &samples {
        let step = (full.len() / 97).max(1);
        let mut variants: Vec<Vec<u8>> = (0..full.len())
            .step_by(step)
            .map(|n| full[..n].to_vec())
            .collect();
        for _ in 0..24 {
            let mut v = full.clone();
            for _ in 0..8 {
                let i = (rnd() as usize) % v.len();
                v[i] = rnd() as u8;
            }
            variants.push(v);
        }
        for (i, v) in variants.iter().enumerate() {
            let p = d.put(&format!("m{i}.{ext}"), v);
            let _ = gallery_media::metadata::read_image_metadata(&p, &limits);
            let _ = decode::decode_still(&p, None, &o);
            let _ = gallery_media::tiff::largest_preview(v);
        }
    }
}
