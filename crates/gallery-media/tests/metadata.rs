//! Still-image metadata for every supported container, and garbled fields.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use gallery_media::Limits;
use gallery_media::fixtures::{self, ExifSpec, HeifSpec, Ifd, RawKind, TiffBuilder, Val, tag};
use gallery_media::metadata::{Metadata, read_image_metadata};
use gallery_types::media::{MediaFormat, MediaKind, Orientation, Rating};

fn read(d: &Dirs, name: &str, bytes: &[u8]) -> Metadata {
    read_image_metadata(&d.put(name, bytes), &Limits::default()).unwrap()
}

fn utc_ms(s: &str) -> i64 {
    s.parse::<gallery_types::time::Timestamp>()
        .unwrap()
        .as_unix_ms()
}

/// The fields every fixture written from `ExifSpec::default()` carries.
fn assert_default_exif(md: &Metadata, what: &str) {
    assert_eq!(md.camera_make.as_deref(), Some("TestCam"), "{what}");
    assert_eq!(md.camera_model.as_deref(), Some("Model 1"), "{what}");
    assert_eq!(md.lens.as_deref(), Some("Test Lens 50mm"), "{what}");
    assert_eq!(md.iso, Some(400), "{what}");
    assert_eq!(md.aperture, Some(2.8), "{what}");
    assert_eq!(md.shutter_s, Some(0.004), "{what}");
    assert_eq!(md.focal_mm, Some(50.0), "{what}");
    let t = md
        .taken
        .unwrap_or_else(|| panic!("{what}: no capture time"));
    assert_eq!(
        t.local.map(|l| l.to_string()).as_deref(),
        Some("2021-07-04T13:45:10"),
        "{what}"
    );
    assert_eq!(t.local.unwrap().0.millisecond(), 250, "{what}");
    assert_eq!(t.offset_min, Some(180), "{what}");
    assert_eq!(
        t.utc.map(|u| u.as_unix_ms()),
        Some(utc_ms("2021-07-04T10:45:10.250Z")),
        "{what}"
    );
    let gps = md.gps.unwrap_or_else(|| panic!("{what}: no GPS"));
    assert!(
        (gps.lat - 59.94).abs() < 1e-9 && (gps.lon - 30.31).abs() < 1e-9,
        "{what}: {gps:?}"
    );
    assert_eq!(gps.alt, Some(12.5), "{what}");
}

fn assert_sample_xmp(md: &Metadata, what: &str) {
    assert_eq!(md.title.as_deref(), Some("Белые ночи & мосты"), "{what}");
    assert_eq!(md.caption.as_deref(), Some("Caption text"), "{what}");
    assert_eq!(md.keywords, vec!["bridge", "Петербург"], "{what}");
    assert_eq!(md.rating, Rating::new(4).ok(), "{what}");
}

#[test]
fn jpeg_exif_and_xmp() {
    let d = Dirs::new();
    let img = fixtures::quadrants(64, 48);
    let spec = ExifSpec {
        orientation: 6,
        ..ExifSpec::default()
    };
    let jpeg = fixtures::jpeg_with_xmp(
        &fixtures::jpeg_with_exif(&img, &spec),
        &fixtures::sample_xmp(),
    );
    let md = read(&d, "a.jpg", &jpeg);
    assert_eq!(md.format, Some(MediaFormat::Jpeg));
    assert_eq!(md.kind, Some(MediaKind::Photo));
    assert_eq!((md.width, md.height), (Some(64), Some(48)));
    assert_eq!(md.orientation, Some(Orientation::RightTop));
    assert_eq!(md.display_dimensions(), Some((48, 64)));
    assert_default_exif(&md, "jpeg");
    assert_sample_xmp(&md, "jpeg");
}

#[test]
fn live_photo_content_identifier_from_the_apple_maker_note() {
    let d = Dirs::new();
    let img = fixtures::quadrants(64, 48);
    let spec = ExifSpec {
        apple_content_id: Some("5c1a4f0e-2b7d-4e8a-9c3f-0d6b7a1e2f30"),
        ..ExifSpec::default()
    };
    let md = read(&d, "live.jpg", &fixtures::jpeg_with_exif(&img, &spec));
    assert_eq!(
        md.content_id.as_deref(),
        Some(fixtures::MOV_CONTENT_ID),
        "upper-cased like the movie's"
    );
    // The rest of the EXIF is unaffected.
    assert_default_exif(&md, "jpeg with maker note");
    let plain = read(
        &d,
        "plain.jpg",
        &fixtures::jpeg_with_exif(&img, &ExifSpec::default()),
    );
    assert_eq!(plain.content_id, None);
}

#[test]
fn capture_time_without_offset_has_no_instant() {
    let d = Dirs::new();
    let spec = ExifSpec {
        offset: None,
        gps: false,
        ..ExifSpec::default()
    };
    let md = read(
        &d,
        "a.jpg",
        &fixtures::jpeg_with_exif(&fixtures::quadrants(16, 16), &spec),
    );
    let t = md.taken.unwrap();
    assert!(t.local.is_some());
    assert_eq!((t.offset_min, t.utc), (None, None));
    assert!(md.gps.is_none());
}

#[test]
fn png_webp_tiff_containers() {
    let d = Dirs::new();
    let img = fixtures::quadrants(40, 20);
    let spec = ExifSpec::default();

    let png = fixtures::png_with_xmp(
        &fixtures::png_with_exif(&img, &spec),
        &fixtures::sample_xmp(),
    );
    let md = read(&d, "a.png", &png);
    assert_eq!(md.format, Some(MediaFormat::Png));
    assert_eq!((md.width, md.height), (Some(40), Some(20)));
    assert_default_exif(&md, "png");
    assert_sample_xmp(&md, "png");

    let md = read(&d, "a.webp", &fixtures::webp_with_exif(&img, &spec));
    assert_eq!(md.format, Some(MediaFormat::Webp));
    assert_eq!((md.width, md.height), (Some(40), Some(20)));
    assert_default_exif(&md, "webp");

    // A TIFF whose IFD0 carries both the image and the EXIF/XMP tags.
    let strip: Vec<u8> = img.as_raw().clone();
    let xmp = fixtures::sample_xmp();
    let ifd0 = fixtures::exif_ifd0(&ExifSpec {
        orientation: 8,
        ..spec.clone()
    })
    .with(tag::IMAGE_WIDTH, Val::Long(vec![40]))
    .with(tag::IMAGE_LENGTH, Val::Long(vec![20]))
    .with(tag::BITS_PER_SAMPLE, Val::Short(vec![8, 8, 8]))
    .with(tag::COMPRESSION, Val::Short(vec![1]))
    .with(tag::PHOTOMETRIC, Val::Short(vec![2]))
    .with(tag::SAMPLES_PER_PIXEL, Val::Short(vec![3]))
    .with(tag::ROWS_PER_STRIP, Val::Long(vec![20]))
    .with(tag::STRIP_OFFSETS, Val::BlobOffset(strip.clone()))
    .with(
        tag::STRIP_BYTE_COUNTS,
        Val::Long(vec![u32::try_from(strip.len()).unwrap()]),
    )
    .with(tag::XMP, Val::Byte(xmp.into_bytes()));
    for (name, builder) in [
        ("le.tif", TiffBuilder::default()),
        ("be.tif", TiffBuilder::big_endian()),
    ] {
        let tif = builder.build(&ifd0);
        let md = read(&d, name, &tif);
        assert_eq!(md.format, Some(MediaFormat::Tiff), "{name}");
        assert_eq!((md.width, md.height), (Some(40), Some(20)), "{name}");
        assert_eq!(md.orientation, Some(Orientation::LeftBottom), "{name}");
        assert_default_exif(&md, name);
        assert_sample_xmp(&md, name);
        // And it decodes, oriented.
        let dec =
            gallery_media::decode::decode_still(&d.input.join(name), None, &opts(&d.output, None))
                .unwrap();
        assert_eq!(dec.image.dimensions(), (40, 20), "{name}");
    }
}

#[test]
fn raw_formats() {
    let d = Dirs::new();
    let img = fixtures::quadrants(64, 48);
    let spec = ExifSpec {
        orientation: 3,
        ..ExifSpec::default()
    };
    for (kind, ext) in [
        (RawKind::Nef, "nef"),
        (RawKind::Rw2, "rw2"),
        (RawKind::Cr2, "cr2"),
        (RawKind::Arw, "arw"),
        (RawKind::Dng, "dng"),
        (RawKind::Orf, "orf"),
    ] {
        let md = read(
            &d,
            &format!("a.{ext}"),
            &fixtures::raw_file(kind, &img, &spec),
        );
        assert_eq!(md.format, Some(MediaFormat::Raw), "{ext}");
        assert_eq!(md.orientation, Some(Orientation::BottomRight), "{ext}");
        assert_default_exif(&md, ext);
        assert!(md.width.is_some() && md.height.is_some(), "{ext}");
    }
}

#[test]
fn rw2_with_exif_only_in_the_embedded_jpeg() {
    // Real RW2 files keep the full EXIF (time, exposure, GPS) in the JpgFromRaw
    // preview; IFD0 has only Panasonic tags and the non-standard 0x55 magic.
    let d = Dirs::new();
    let img = fixtures::quadrants(64, 48);
    let jpeg = fixtures::jpeg_with_exif(&img, &ExifSpec::default());
    let ifd0 = Ifd::new()
        .with(tag::IMAGE_WIDTH, Val::Long(vec![128]))
        .with(tag::IMAGE_LENGTH, Val::Long(vec![96]))
        .with(tag::RW2_JPG_FROM_RAW, Val::Undefined(jpeg));
    let rw2 = TiffBuilder {
        magic: 0x55,
        ..TiffBuilder::default()
    }
    .build(&ifd0);
    assert!(rw2.starts_with(b"IIU\0"));
    let md = read(&d, "P1000001.RW2", &rw2);
    assert_eq!(md.format, Some(MediaFormat::Raw));
    assert_default_exif(&md, "rw2");
}

#[test]
fn heif_container_metadata() {
    let d = Dirs::new();
    // irot 1 (90° anticlockwise) then imir mode 0 (top↔bottom) — HEIF
    // transformations supersede the EXIF orientation inside the file.
    let heic = fixtures::heif_file(&HeifSpec {
        tiles: vec![fixtures::fake_hevc_item(400, 300)],
        width: 400,
        height: 300,
        irot: Some(1),
        imir: Some(0),
        exif: Some(fixtures::exif_tiff(&ExifSpec {
            orientation: 6,
            ..ExifSpec::default()
        })),
        xmp: Some(fixtures::sample_xmp()),
        ..HeifSpec::default()
    });
    let md = read(&d, "IMG_0001.HEIC", &heic);
    assert_eq!(md.format, Some(MediaFormat::Heif));
    assert_eq!((md.width, md.height), (Some(400), Some(300)));
    // Rotate the display 90° anticlockwise (EXIF 8), then flip it top↔bottom:
    // EXIF 8 + vertical flip = transverse… computed by the orientation algebra.
    assert_eq!(
        md.orientation,
        Some(Orientation::LeftBottom.flip_vertical())
    );
    assert_default_exif(&md, "heic");
    assert_sample_xmp(&md, "heic");
}

#[test]
fn heif_clean_aperture_is_the_stored_size() {
    let d = Dirs::new();
    // A 200×100 clean aperture of a 400×300 item, then a quarter turn: the stored
    // (decoded and cropped) size is 200×100, displayed 100×200.
    let heic = fixtures::heif_file(&HeifSpec {
        tiles: vec![fixtures::fake_hevc_item(400, 300)],
        width: 400,
        height: 300,
        clap: Some((200, 100, 0, 0)),
        irot: Some(1),
        ..HeifSpec::default()
    });
    let md = read(&d, "IMG_0002.HEIC", &heic);
    assert_eq!((md.width, md.height), (Some(200), Some(100)));
    assert_eq!(md.orientation, Some(Orientation::LeftBottom));
    // imir mode 1 is a left↔right mirror (EXIF 2).
    let heic = fixtures::heif_file(&HeifSpec {
        tiles: vec![fixtures::fake_hevc_item(400, 300)],
        width: 400,
        height: 300,
        imir: Some(1),
        ..HeifSpec::default()
    });
    let md = read(&d, "IMG_0003.HEIC", &heic);
    assert_eq!(md.orientation, Some(Orientation::TopRight));
}

#[test]
fn garbled_fields_become_none() {
    let d = Dirs::new();
    let exif = Ifd::new()
        .with(
            tag::DATE_TIME_ORIGINAL,
            Val::Ascii("0000:00:00 00:00:00".into()),
        )
        .with(tag::OFFSET_TIME_ORIGINAL, Val::Ascii("+99:99".into()))
        .with(tag::ISO, Val::Short(vec![0]))
        .with(tag::F_NUMBER, Val::Rational(vec![(28, 0)]))
        .with(tag::EXPOSURE_TIME, Val::Ascii("fast".into()))
        .with(tag::FOCAL_LENGTH, Val::Rational(vec![(0, 1)]))
        .with(tag::LENS_MODEL, Val::Ascii("   ".into()));
    let gps = Ifd::new()
        .with(tag::GPS_LAT_REF, Val::Ascii("N".into()))
        .with(tag::GPS_LAT, Val::Rational(vec![(95, 1), (0, 1), (0, 1)]))
        .with(tag::GPS_LON_REF, Val::Ascii("E".into()))
        .with(tag::GPS_LON, Val::Rational(vec![(30, 1)]));
    let ifd0 = Ifd::new()
        .with(tag::MAKE, Val::Ascii("\0\0".into()))
        .with(tag::ORIENTATION, Val::Short(vec![42]))
        .with(
            tag::IMAGE_DESCRIPTION,
            Val::Ascii("OLYMPUS DIGITAL CAMERA".into()),
        )
        .with(tag::EXIF_IFD, Val::Ifds(vec![exif]))
        .with(tag::GPS_IFD, Val::Ifds(vec![gps]));
    let mut app1 = b"Exif\0\0".to_vec();
    app1.extend(TiffBuilder::default().build(&ifd0));
    let jpeg =
        fixtures::jpeg_insert_app(&fixtures::jpeg(&fixtures::quadrants(16, 16), 80), 1, &app1);
    let xmp = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:Rating="seven" xmp:CreateDate="yesterday"/>
</rdf:RDF></x:xmpmeta>"#;
    let md = read(&d, "g.jpg", &fixtures::jpeg_with_xmp(&jpeg, xmp));
    assert_eq!(md.format, Some(MediaFormat::Jpeg));
    assert_eq!((md.width, md.height), (Some(16), Some(16)));
    assert_eq!(md.camera_make, None);
    assert_eq!(md.orientation, None);
    assert_eq!(md.caption, None);
    assert_eq!(md.taken, None);
    assert_eq!(md.iso, None);
    assert_eq!(md.aperture, None);
    assert_eq!(md.shutter_s, None);
    assert_eq!(md.focal_mm, None);
    assert_eq!(md.lens, None);
    assert_eq!(md.gps, None);
    assert_eq!(md.rating, None);

    // A broken EXIF block and a broken XMP packet still give the frame size.
    let mut app1 = b"Exif\0\0II*\0\xff\xff\xff\xff".to_vec();
    app1.extend_from_slice(&[0xaa; 32]);
    let jpeg =
        fixtures::jpeg_insert_app(&fixtures::jpeg(&fixtures::quadrants(16, 8), 80), 1, &app1);
    let md = read(
        &d,
        "b.jpg",
        &fixtures::jpeg_with_xmp(&jpeg, "<x:xmpmeta><<<"),
    );
    assert_eq!((md.width, md.height), (Some(16), Some(8)));
    assert_eq!(md.taken, None);
}

#[test]
fn unknown_and_unreadable_files() {
    let d = Dirs::new();
    let p = d.put("a.txt", b"hello world, not an image");
    assert!(matches!(
        read_image_metadata(&p, &Limits::default()),
        Err(gallery_media::MediaError::Unsupported(_))
    ));
    let missing = d.input.join("missing.jpg");
    let e = read_image_metadata(&missing, &Limits::default()).unwrap_err();
    assert_eq!(e.kind(), gallery_media::ErrorKind::NotFound);
    // A video gets its format here; the rest comes from ffprobe (worker `Metadata`).
    let md = read(&d, "a.mp4", b"\0\0\0\x18ftypisom\0\0\0\0isommp42");
    assert_eq!(
        (md.format, md.kind),
        (Some(MediaFormat::Mp4), Some(MediaKind::Video))
    );
}
