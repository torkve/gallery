//! Smoke tests of the real models on tract. They skip (pass with a message) when the
//! model files are absent: run `gallery models fetch --dir models` at the repository
//! root, or point `GALLERY_MODELS_DIR` at a directory holding them. The portrait test
//! also needs the evaluation set (`models/eval/`).

#![cfg(feature = "tract")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stderr)]

use std::path::PathBuf;

use gallery_faces::align::align_landmarks;
use gallery_faces::engine::yunet::YuNetParams;
use gallery_faces::engine::{Backend, FaceEngine};
use gallery_faces::models::{self, FileState};
use gallery_faces::vectors::dot;
use image::RgbImage;
use image::imageops::{self, FilterType};

fn models_dir() -> PathBuf {
    std::env::var_os("GALLERY_MODELS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../models"))
}

fn engine() -> Option<std::sync::Arc<dyn FaceEngine>> {
    let dir = models_dir();
    for id in [models::DEFAULT_DETECTOR, models::DEFAULT_RECOGNIZER] {
        let spec = models::find(id).unwrap();
        match models::verify_file(&dir, spec) {
            Ok(FileState::Ok) => {}
            other => {
                eprintln!(
                    "SKIP: model {id} not usable in {} ({other:?})",
                    dir.display()
                );
                return None;
            }
        }
    }
    let params = YuNetParams {
        input_edge: 640,
        ..YuNetParams::default()
    };
    Some(
        gallery_faces::engine::load(
            Backend::Tract,
            &dir,
            models::DEFAULT_DETECTOR,
            models::DEFAULT_RECOGNIZER,
            params,
            None,
        )
        .expect("verified models load"),
    )
}

#[test]
fn models_load_and_run_on_synthetic_input() {
    let Some(e) = engine() else { return };
    // A blank image has no faces.
    let blank = RgbImage::new(320, 240);
    assert!(e.detect(&blank).unwrap().is_empty());
    // Any 112×112 crop gives a unit-length 128-d embedding; the same input the same one.
    let crop = RgbImage::from_fn(112, 112, |x, y| {
        image::Rgb([(x * 2) as u8, (y * 2) as u8, 128])
    });
    let a = e.embed(&crop).unwrap();
    assert_eq!(a.len(), 128);
    assert!((dot(&a, &a) - 1.0).abs() < 1e-4);
    assert_eq!(e.embed(&crop).unwrap(), a);
    assert!(e.embed(&RgbImage::new(100, 100)).is_err());
}

#[test]
fn finds_and_embeds_a_real_portrait() {
    let Some(e) = engine() else { return };
    let eval = models_dir().join("eval");
    let (Ok(a), Ok(b)) = (
        image::open(eval.join("sunita_williams/1.jpg")),
        image::open(eval.join("barack_obama/1.jpg")),
    ) else {
        eprintln!("SKIP: evaluation images not present in {}", eval.display());
        return;
    };
    let mut embs = Vec::new();
    for img in [a, b] {
        let img = img.to_rgb8();
        let s = 640.0 / img.width().max(img.height()) as f32;
        let img = imageops::resize(
            &img,
            (img.width() as f32 * s) as u32,
            (img.height() as f32 * s) as u32,
            FilterType::Triangle,
        );
        let d = e.detect(&img).unwrap();
        assert!(!d.is_empty(), "portrait has a face");
        let f = d
            .iter()
            .max_by(|x, y| (x.rect.w * x.rect.h).total_cmp(&(y.rect.w * y.rect.h)))
            .unwrap();
        assert!(f.score > 0.8);
        for p in &f.landmarks {
            assert!(
                p[0] >= f.rect.x && p[0] <= f.rect.x + f.rect.w,
                "landmark inside box"
            );
            assert!(p[1] >= f.rect.y && p[1] <= f.rect.y + f.rect.h);
        }
        // Eyes above the mouth, image-left eye first.
        assert!(f.landmarks[0][0] < f.landmarks[1][0]);
        assert!(f.landmarks[0][1] < f.landmarks[3][1]);
        let info = e.recognizer();
        let crop = align_landmarks(&img, &f.landmarks, &info.template, info.crop_size).unwrap();
        embs.push(e.embed(&crop).unwrap());
    }
    assert!(
        dot(&embs[0], &embs[1]) < 0.42,
        "two different people are not a match"
    );
}
