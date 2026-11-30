//! Peak memory of a full-resolution straightened render. A test binary of its own so
//! the process's peak resident size (`VmHWM`, reset through `/proc/self/clear_refs`)
//! measures this render alone.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use gallery_media::color::ColorOutcome;
use gallery_media::decode::{Decoded, SourceKind};
use gallery_media::derive::{self, OutputSpec, Variant};
use gallery_media::render::{self, RenderOptions};
use gallery_types::edits::{Adjustments, Edits};
use gallery_types::media::Orientation;
use image::{Rgb, RgbImage};

/// A `/proc/self/status` field in bytes.
fn status_bytes(field: &str) -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = s.lines().find(|l| l.starts_with(field))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024)
}

/// 45° without a crop would render a canvas of twice the source area (and the
/// full-size output used to copy it). The render is bounded to the source's pixel count
/// and the full-size output is written from the prepared buffer: about 1.3 source sizes
/// above the baseline here, against about 3.2 without the bound.
#[test]
fn full_size_straighten_without_crop_is_bounded_by_the_source_size() {
    let (w, h) = (3000u32, 2000u32);
    let src_bytes = u64::from(w) * u64::from(h) * 3;
    let img = RgbImage::from_fn(w, h, |x, y| {
        Rgb([(x % 251) as u8, (y % 241) as u8, ((x + y) % 239) as u8])
    });
    let decoded = Decoded {
        image: img,
        orientation: Orientation::TopLeft,
        source: SourceKind::Image,
        color: ColorOutcome::NoProfile,
    };
    let edits = Edits {
        straighten_deg: Some(45.0),
        orientation: Some(Orientation::RightTop),
        adjustments: Some(Adjustments {
            exposure: 2.0,
            ..Adjustments::default()
        }),
        ..Edits::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("full.jpg");
    let outputs = [OutputSpec {
        variant: Variant::Full {
            max_edge: None,
            quality: 80,
        },
        path: out.clone(),
    }];

    // Reset the peak to the current resident size (the source image is resident).
    let measurable = std::fs::write("/proc/self/clear_refs", "5").is_ok();
    let base = status_bytes("VmRSS:").unwrap_or(0);

    let opts = RenderOptions {
        max_output_edge: outputs.iter().map(|o| o.variant.max_edge()).max(),
        keep_unedited: false,
    };
    let prepared = render::prepare(decoded, Some(&edits), opts).unwrap();
    let (pw, ph) = prepared.image.dimensions();
    assert!(
        u64::from(pw) * u64::from(ph) <= u64::from(w) * u64::from(h),
        "{pw}x{ph}"
    );
    // The nominal size is the 45° canvas: 3536 × 3536, oriented.
    assert_eq!(prepared.full_size, (3536, 3536));
    let info = derive::write_prepared(prepared, &outputs).unwrap();
    assert_eq!((info[0].width, info[0].height), (pw, ph));
    assert!(out.exists());

    let peak = status_bytes("VmHWM:").unwrap_or(0);
    eprintln!(
        "source {src_bytes} B, peak above baseline {} B",
        peak.saturating_sub(base)
    );
    if measurable && peak > 0 {
        let extra = peak.saturating_sub(base);
        assert!(
            extra < src_bytes * 5 / 2,
            "peak {extra} B above baseline for a {src_bytes} B source"
        );
    }
}
