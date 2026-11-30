//! `Derivatives::oriented_pixels`: raw, oriented, uncropped pixels from the worker
//! (the face pipeline's input), never cached.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use gallery_media::cache::DerivativeCache;
use gallery_media::fixtures::{self, ExifSpec};
use gallery_media::{Derivatives, MediaWorkerPool, Source};
use gallery_types::edits::{Adjustments, CropBox, Dimensions, Edits};
use gallery_types::hash::Sha256Digest;
use gallery_types::media::{MediaKind, Orientation};

#[tokio::test(flavor = "multi_thread")]
async fn oriented_pixels_apply_orientation_only_and_leave_no_files() {
    let d = Dirs::new();
    let cache = DerivativeCache::open(d.tmp.path().join("cache")).unwrap();
    let mut cfg = worker_config(&d);
    cfg.policy.write_dir = cache.scratch_dir();
    let producer = Derivatives::new(MediaWorkerPool::new(cfg), cache).unwrap();
    let input = d.put(
        "a.jpg",
        &fixtures::jpeg_with_exif(
            &fixtures::quadrants(600, 400),
            &ExifSpec {
                orientation: 6,
                ..ExifSpec::default()
            },
        ),
    );
    let mut src = Source {
        sha256: Sha256Digest([7; 32]),
        edits_rev: 3,
        kind: MediaKind::Photo,
        input,
        development: None,
        edits: None,
    };
    // EXIF orientation 6: one clockwise quarter turn.
    let img = producer.oriented_pixels(&src, 300).await.unwrap();
    assert_eq!(img.dimensions(), (200, 300));
    assert_quadrants(&img, [BLUE, RED, WHITE, GREEN], 40, "exif 6");

    // A crop and colour edits are ignored; an orientation edit replaces the EXIF one.
    src.edits = Some(Edits {
        basis: Some(Dimensions {
            width: 600,
            height: 400,
        }),
        crop: Some(CropBox {
            left: 0,
            top: 0,
            right: 99,
            bottom: 99,
        }),
        orientation: Some(Orientation::TopLeft),
        adjustments: Some(Adjustments {
            exposure: 1.0,
            ..Adjustments::default()
        }),
        ..Edits::default()
    });
    let img = producer.oriented_pixels(&src, 2048).await.unwrap();
    assert_eq!(img.dimensions(), (600, 400));
    assert_quadrants(&img, [RED, GREEN, BLUE, WHITE], 40, "edited orientation 1");

    // The cached-derivative API refuses the raw variant.
    assert!(
        producer
            .derivative(&src, gallery_media::Variant::Rgb { max_edge: 256 })
            .await
            .is_err()
    );
    let cache = producer.cache();
    assert_eq!(std::fs::read_dir(cache.scratch_dir()).unwrap().count(), 0);
    assert_eq!(cache.usage().unwrap().files, 0, "raw pixels are not cached");
}
