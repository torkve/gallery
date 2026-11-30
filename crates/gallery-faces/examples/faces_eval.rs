//! Accuracy and speed check of the real models on a downloaded evaluation set.
//!
//! ```text
//! cargo run --release -p gallery-faces --example faces_eval -- \
//!     [--models DIR] [--eval DIR] [--detector ID] [--recognizer ID] [--engine tract|ort]
//! ```
//!
//! `DIR/eval/manifest.json` lists public-domain / CC-licensed images (see the report
//! of package 6): portraits with an `identity`, group photos with `expected_faces`.
//! Reports detection recall (portraits: ≥ 1 face; groups: detected / expected),
//! verification accuracy over all portrait pairs (best-threshold accuracy, TAR at
//! fixed FAR, and accuracy at the catalogue threshold), landmark statistics relative
//! to the box, quality-factor ranges, the embedding agreement of box-only alignment
//! with landmark alignment, robustness to orientation, down-scaling and blur, and
//! timings including a brute-force kNN benchmark.

use std::path::PathBuf;
use std::time::Instant;

use gallery_faces::align::{align_landmarks, landmarks_from_box};
use gallery_faces::engine::yunet::YuNetParams;
use gallery_faces::engine::{Backend, Detection, FaceEngine};
use gallery_faces::models;
use gallery_faces::quality::{QualityParams, quality};
use gallery_faces::vectors::{Matrix, dot, normalize, top_k};
use image::RgbImage;
use image::imageops::{self, FilterType};

struct Args {
    models: PathBuf,
    eval: PathBuf,
    detector: String,
    recognizer: String,
    backend: Backend,
    score: f32,
    edge: u32,
}

fn args() -> Args {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../models");
    let mut a = Args {
        models: root.clone(),
        eval: root.join("eval"),
        detector: models::DEFAULT_DETECTOR.into(),
        recognizer: models::DEFAULT_RECOGNIZER.into(),
        backend: Backend::Tract,
        score: YuNetParams::default().score_threshold,
        edge: YuNetParams::default().input_edge,
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let v = it.next().unwrap_or_default();
        match k.as_str() {
            "--models" => a.models = v.into(),
            "--eval" => a.eval = v.into(),
            "--detector" => a.detector = v,
            "--recognizer" => a.recognizer = v,
            "--engine" => {
                a.backend = if v == "ort" {
                    Backend::Ort
                } else {
                    Backend::Tract
                }
            }
            "--score" => a.score = v.parse().unwrap_or(a.score),
            "--edge" => a.edge = v.parse().unwrap_or(a.edge),
            _ => eprintln!("unknown argument {k}"),
        }
    }
    a
}

fn fit(img: RgbImage, edge: u32) -> RgbImage {
    let (w, h) = img.dimensions();
    let m = w.max(h);
    if m <= edge {
        return img;
    }
    let s = edge as f32 / m as f32;
    imageops::resize(
        &img,
        (w as f32 * s) as u32,
        (h as f32 * s) as u32,
        FilterType::Triangle,
    )
}

fn largest(d: &[Detection]) -> Option<&Detection> {
    d.iter()
        .max_by(|a, b| (a.rect.w * a.rect.h).total_cmp(&(b.rect.w * b.rect.h)))
}

fn embed(
    engine: &dyn FaceEngine,
    img: &RgbImage,
    lm: &[[f32; 2]; 5],
) -> Option<(Vec<f32>, RgbImage)> {
    let info = engine.recognizer();
    let crop = align_landmarks(img, lm, &info.template, info.crop_size)?;
    let v = engine.embed(&crop).ok()?;
    Some((v, crop))
}

#[allow(clippy::print_stdout)]
fn main() {
    let a = args();
    let t0 = Instant::now();
    let params = YuNetParams {
        score_threshold: a.score,
        input_edge: a.edge,
        ..YuNetParams::default()
    };
    let engine = match gallery_faces::engine::load(
        a.backend,
        &a.models,
        &a.detector,
        &a.recognizer,
        params,
        None,
    ) {
        Ok(e) => e,
        Err(e) => {
            println!("SKIP: cannot load models from {}: {e}", a.models.display());
            return;
        }
    };
    println!(
        "engine {:?}: {} + {} loaded in {:?}",
        a.backend,
        a.detector,
        a.recognizer,
        t0.elapsed()
    );
    let manifest: serde_json::Value = match std::fs::read(a.eval.join("manifest.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
    {
        Some(m) => m,
        None => {
            println!("SKIP: no {}/manifest.json", a.eval.display());
            return;
        }
    };
    let entries = manifest.as_array().cloned().unwrap_or_default();
    let qp = QualityParams::default();
    let mut portraits: Vec<(String, Vec<f32>)> = Vec::new();
    let mut box_vs_lm: Vec<f32> = Vec::new();
    let mut lm_rel = [[0.0f64; 2]; 5];
    let mut lm_n = 0.0;
    let mut det_ms = Vec::new();
    let mut emb_ms = Vec::new();
    let (mut p_total, mut p_found) = (0, 0);
    let (mut g_expected, mut g_found) = (0u32, 0u32);
    let mut qualities: Vec<(f32, f32, f32, f32, f32)> = Vec::new();
    let mut rot_ok = 0;
    let mut rot_found = 0;
    let mut rot180 = 0;
    let mut reproj_ok = 0;
    let mut scale_rows = Vec::new();
    let mut blur_rows: Vec<(f32, f32, f32, f32)> = Vec::new();
    for e in &entries {
        let file = e["file"].as_str().unwrap_or_default();
        let Ok(img) = image::open(a.eval.join(file)) else {
            println!("cannot decode {file}");
            continue;
        };
        let img = fit(img.to_rgb8(), 2048);
        let t = Instant::now();
        let dets = engine.detect(&img).unwrap_or_default();
        det_ms.push(t.elapsed().as_secs_f64() * 1e3);
        let identity = e["identity"].as_str();
        if let Some(id) = identity {
            p_total += 1;
            let Some(d) = largest(&dets) else {
                println!("MISS portrait {file}");
                continue;
            };
            p_found += 1;
            for (i, p) in d.landmarks.iter().enumerate() {
                lm_rel[i][0] += f64::from((p[0] - d.rect.x) / d.rect.w);
                lm_rel[i][1] += f64::from((p[1] - d.rect.y) / d.rect.h);
            }
            lm_n += 1.0;
            let t = Instant::now();
            let Some((v, crop)) = embed(engine.as_ref(), &img, &d.landmarks) else {
                continue;
            };
            emb_ms.push(t.elapsed().as_secs_f64() * 1e3);
            let q = quality(
                &qp,
                d.rect.w.min(d.rect.h),
                Some(d.score),
                &crop,
                Some(&d.landmarks),
            );
            qualities.push((q.score, q.size, q.sharpness, q.pose, q.laplacian_var));
            if let Some((vb, _)) = embed(engine.as_ref(), &img, &landmarks_from_box(&d.rect)) {
                box_vs_lm.push(dot(&v, &vb));
            }
            // Orientation: rotate 90° and check the face is found with the same identity.
            let rot = imageops::rotate90(&img);
            if let Some(dr) = largest(&engine.detect(&rot).unwrap_or_default()) {
                rot_found += 1;
                if let Some((vr, _)) = embed(engine.as_ref(), &rot, &dr.landmarks)
                    && dot(&v, &vr) > 0.6
                {
                    rot_ok += 1;
                }
            }
            // Re-projected landmarks (what the orientation trigger does to boxes): the
            // aligned crop of the rotated image must match the upright one.
            let h0 = img.height() as f32;
            let lm_r = d.landmarks.map(|[x, y]| [h0 - 1.0 - y, x]);
            if let Some((vr, _)) = embed(engine.as_ref(), &rot, &lm_r)
                && dot(&v, &vr) > 0.95
            {
                reproj_ok += 1;
            }
            if !engine
                .detect(&imageops::rotate180(&img))
                .unwrap_or_default()
                .is_empty()
            {
                rot180 += 1;
            }
            // Down-scaling: face side in pixels vs detection and self-similarity.
            for target in [64.0f32, 40.0, 24.0] {
                let s = (target / d.rect.w.min(d.rect.h)).min(1.0);
                let small = imageops::resize(
                    &img,
                    ((img.width() as f32 * s) as u32).max(1),
                    ((img.height() as f32 * s) as u32).max(1),
                    FilterType::Triangle,
                );
                let found = largest(&engine.detect(&small).unwrap_or_default()).copied();
                let emb = found.and_then(|ds| {
                    embed(engine.as_ref(), &small, &ds.landmarks).map(|(vs, crop)| {
                        let q = quality(
                            &qp,
                            ds.rect.w.min(ds.rect.h),
                            Some(ds.score),
                            &crop,
                            Some(&ds.landmarks),
                        );
                        (dot(&v, &vs), q.score)
                    })
                });
                scale_rows.push((target, found.is_some(), emb.map(|e| e.0), emb.map(|e| e.1)));
                // Gaussian blur of the full-size image: quality and self-similarity.
                if target == 64.0 {
                    let blurred = imageops::blur(&img, d.rect.w.min(d.rect.h) / 40.0);
                    if let Some(db) = largest(&engine.detect(&blurred).unwrap_or_default())
                        && let Some((vb, crop)) = embed(engine.as_ref(), &blurred, &db.landmarks)
                    {
                        let q = quality(
                            &qp,
                            db.rect.w.min(db.rect.h),
                            Some(db.score),
                            &crop,
                            Some(&db.landmarks),
                        );
                        blur_rows.push((dot(&v, &vb), q.score, q.sharpness, q.laplacian_var));
                    }
                }
            }
            portraits.push((id.to_owned(), v));
        } else {
            let exp = e["expected_faces"].as_u64().unwrap_or(0) as u32;
            g_expected += exp;
            g_found += (dets.len() as u32).min(exp);
            println!("group {file}: {} detected / {exp} expected", dets.len());
        }
    }
    println!("\n== detection");
    println!("portraits with a face: {p_found}/{p_total}");
    println!(
        "group faces: {g_found}/{g_expected} ({:.1} %)",
        100.0 * f64::from(g_found) / f64::from(g_expected.max(1))
    );
    println!(
        "rotated 90°: face found {rot_found}/{p_found}, found and matched {rot_ok}/{p_found}; rotated 180°: found {rot180}/{p_found}; re-projected landmarks on the 90° image match (cos > 0.95): {reproj_ok}/{p_found}"
    );
    for target in [64.0f32, 40.0, 24.0] {
        let rows: Vec<_> = scale_rows.iter().filter(|r| r.0 == target).collect();
        let found = rows.iter().filter(|r| r.1).count();
        let sims: Vec<f32> = rows.iter().filter_map(|r| r.2).collect();
        let qs: Vec<f32> = rows.iter().filter_map(|r| r.3).collect();
        let mean = sims.iter().sum::<f32>() / sims.len().max(1) as f32;
        let qmean = qs.iter().sum::<f32>() / qs.len().max(1) as f32;
        println!(
            "face side ~{target} px: found {found}/{}, mean self-similarity {mean:.3}, mean quality {qmean:.2}",
            rows.len()
        );
    }
    let n = blur_rows.len().max(1) as f32;
    println!(
        "blurred (σ = face/40): {} faces, mean self-similarity {:.3}, quality {:.2}, sharpness {:.2}, laplacian var {:.0}",
        blur_rows.len(),
        blur_rows.iter().map(|r| r.0).sum::<f32>() / n,
        blur_rows.iter().map(|r| r.1).sum::<f32>() / n,
        blur_rows.iter().map(|r| r.2).sum::<f32>() / n,
        blur_rows.iter().map(|r| r.3).sum::<f32>() / n
    );
    println!("\n== landmarks relative to the box (mean)");
    for (i, r) in lm_rel.iter().enumerate() {
        println!("  {i}: ({:.3}, {:.3})", r[0] / lm_n, r[1] / lm_n);
    }
    box_vs_lm.sort_by(f32::total_cmp);
    if !box_vs_lm.is_empty() {
        println!(
            "box-only vs landmark alignment cosine: min {:.3} median {:.3}",
            box_vs_lm[0],
            box_vs_lm[box_vs_lm.len() / 2]
        );
    }
    println!("\n== quality (score, size, sharpness, pose, laplacian var)");
    for q in &qualities {
        println!("  {:.2} {:.2} {:.2} {:.2} {:.0}", q.0, q.1, q.2, q.3, q.4);
    }

    println!("\n== verification over {} portraits", portraits.len());
    let mut genuine = Vec::new();
    let mut impostor = Vec::new();
    for i in 0..portraits.len() {
        for j in i + 1..portraits.len() {
            let s = dot(&portraits[i].1, &portraits[j].1);
            if portraits[i].0 == portraits[j].0 {
                genuine.push(s);
            } else {
                impostor.push(s);
            }
        }
    }
    genuine.sort_by(f32::total_cmp);
    impostor.sort_by(f32::total_cmp);
    let acc = |t: f32| {
        let tp = genuine.iter().filter(|s| **s >= t).count();
        let tn = impostor.iter().filter(|s| **s < t).count();
        (tp + tn) as f64 / (genuine.len() + impostor.len()).max(1) as f64
    };
    let tar =
        |t: f32| genuine.iter().filter(|s| **s >= t).count() as f64 / genuine.len().max(1) as f64;
    let far =
        |t: f32| impostor.iter().filter(|s| **s >= t).count() as f64 / impostor.len().max(1) as f64;
    let mut best = (0.0, 0.0f32);
    for k in 0..100 {
        let t = k as f32 / 100.0;
        if acc(t) > best.0 {
            best = (acc(t), t);
        }
    }
    println!(
        "pairs: {} genuine, {} impostor",
        genuine.len(),
        impostor.len()
    );
    if let (Some(g0), Some(i1)) = (genuine.first(), impostor.last()) {
        println!(
            "genuine min {g0:.3} median {:.3}; impostor max {i1:.3} median {:.3}",
            genuine[genuine.len() / 2],
            impostor[impostor.len() / 2]
        );
    }
    println!("best accuracy {:.4} at threshold {:.2}", best.0, best.1);
    for t in [0.30f32, 0.363, 0.40, 0.42, 0.45, 0.50] {
        println!(
            "threshold {t:.3}: accuracy {:.4}, TAR {:.3}, FAR {:.4}",
            acc(t),
            tar(t),
            far(t)
        );
    }
    let mut kelly = Vec::new();
    for i in 0..portraits.len() {
        for j in i + 1..portraits.len() {
            let (x, y) = (&portraits[i].0, &portraits[j].0);
            if (x == "mark_kelly" && y == "scott_kelly")
                || (x == "scott_kelly" && y == "mark_kelly")
            {
                kelly.push(dot(&portraits[i].1, &portraits[j].1));
            }
        }
    }
    println!("identical twins (Kelly) impostor pairs: {kelly:.3?}");
    let mut non_twin: Vec<f32> = Vec::new();
    let mut idx_pairs = Vec::new();
    for i in 0..portraits.len() {
        for j in i + 1..portraits.len() {
            let (x, y) = (&portraits[i].0, &portraits[j].0);
            let twins = x.ends_with("_kelly") && y.ends_with("_kelly");
            if x != y && !twins {
                non_twin.push(dot(&portraits[i].1, &portraits[j].1));
            }
            if x == y {
                idx_pairs.push((dot(&portraits[i].1, &portraits[j].1), x.clone()));
            }
        }
    }
    non_twin.sort_by(f32::total_cmp);
    if let Some(m) = non_twin.last() {
        let p99 = non_twin[(non_twin.len() * 99 / 100).min(non_twin.len() - 1)];
        println!("impostors without the twins: max {m:.3}, 99th percentile {p99:.3}");
    }
    idx_pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    println!(
        "weakest genuine pairs: {:?}",
        &idx_pairs[..idx_pairs.len().min(6)]
    );

    println!("\n== timings");
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;
    println!(
        "detect: mean {:.1} ms over {} images (≤ 2048 px, input edge {})",
        mean(&det_ms),
        det_ms.len(),
        a.edge
    );
    println!("embed: mean {:.1} ms", mean(&emb_ms));
    let dim = engine.recognizer().dim;
    for n in [10_000usize, 100_000] {
        let mut m = Matrix::new(dim);
        let mut x = 12345u64;
        for _ in 0..n {
            let mut v: Vec<f32> = (0..dim)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    (x % 2000) as f32 / 1000.0 - 1.0
                })
                .collect();
            normalize(&mut v);
            m.push(&v);
        }
        let q = m.row(0).to_vec();
        let t = Instant::now();
        let reps = 50;
        for _ in 0..reps {
            std::hint::black_box(top_k(&m, &q, 16, 0.3, Some(0)));
        }
        let per = t.elapsed().as_secs_f64() / f64::from(reps);
        println!(
            "kNN brute force over {n} × {dim}: {:.2} ms per query → full graph {:.1} s, 1000 new faces {:.2} s",
            per * 1e3,
            per * n as f64,
            per * 1000.0
        );
    }
}
