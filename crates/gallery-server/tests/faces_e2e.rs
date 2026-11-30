//! The face pipeline end to end through the real sandboxed media worker: a PNG with
//! an EXIF orientation is decoded by `gallery media-worker`, the fake engine finds the
//! painted faces in the oriented pixels, boxes land in the oriented frame, and the
//! crop route serves a JPEG from the derivative cache.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use gallery_db::jobs::{self, JobContext, JobHandler};
use gallery_faces::engine::fake::{FakeEngine, paint_face};
use gallery_faces::image::RgbImage;
use gallery_faces::jobs::{FacesJob, MediaPayload, media_job};
use gallery_faces::{Faces, FacesSettings};
use gallery_library::ingest::derive::MediaDerivatives;
use gallery_library::roots::{RootKind, ensure_root};
use gallery_library::testing::MediaFixture;
use gallery_media::fixtures::{self, ExifSpec};
use gallery_server::faces_setup::MediaPixels;
use gallery_server::testing::{TEST_NOW, TestApp, browser_request};
use gallery_types::MediaFormat;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oriented_pixels_from_the_worker_feed_the_pipeline() {
    let app = TestApp::with_config(|c| {
        c.workers.media_worker_program = Some(env!("CARGO_BIN_EXE_gallery").into());
    });
    let state = app.state().clone();
    let root = state.config().library.roots[0].clone();
    std::fs::create_dir_all(&root).unwrap();
    // Stored 800×600 with EXIF orientation 6 (displayed 600×800, turned clockwise).
    let mut img = RgbImage::new(800, 600);
    paint_face(&mut img, 100, 100, 120, [240, 20, 20]);
    paint_face(&mut img, 500, 300, 120, [20, 240, 20]);
    let png = fixtures::png_with_exif(
        &img,
        &ExifSpec {
            orientation: 6,
            ..ExifSpec::default()
        },
    );
    std::fs::write(root.join("faces.png"), &png).unwrap();
    let r = root.clone();
    let size = png.len() as i64;
    let media = state
        .db()
        .write(move |tx| {
            let root_id = ensure_root(tx, &r, RootKind::Library, TEST_NOW)?;
            let mut f = MediaFixture::new(root_id, "faces.png");
            f.format = MediaFormat::Png;
            f.size = size;
            f.insert(tx, TEST_NOW)
        })
        .await
        .unwrap();

    let pixels = Arc::new(MediaPixels::new(
        MediaDerivatives::new(state.ingest().clone()),
        state.clock(),
    ));
    let faces = Faces::new(
        state.db().clone(),
        FacesSettings::default(),
        Some(Arc::new(FakeEngine::new())),
        pixels,
        "",
        "",
    );
    let handler = FacesJob::new(faces.pipeline().unwrap());
    state
        .db()
        .enqueue(media_job::<FacesJob>(media), TEST_NOW)
        .await
        .unwrap();
    let job = state
        .db()
        .write(|tx| {
            jobs::claim(
                tx,
                FacesJob::KIND,
                "test",
                Duration::from_secs(600),
                TEST_NOW,
            )
        })
        .await
        .unwrap()
        .unwrap();
    let ctx = JobContext::new(state.db().clone(), job, state.clock());
    handler
        .run(ctx.clone(), MediaPayload { media_id: media })
        .await
        .unwrap();
    assert!(ctx.is_completed());

    let rows: Vec<(f64, f64, f64, f64)> = state
        .db()
        .read(move |tx| {
            tx.prepare(
                "SELECT box_x, box_y, box_w, box_h FROM faces WHERE media_id = ?1 ORDER BY box_x",
            )?
            .query_map([media], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    // Red at stored (100, 100, 120×120): displayed x = 1 − (100 + 120)/600, y = 100/800.
    let close = |a: f64, b: f64| (a - b).abs() < 0.01;
    let red = rows[1];
    assert!(
        close(red.0, 1.0 - 220.0 / 600.0)
            && close(red.1, 100.0 / 800.0)
            && close(red.2, 0.2)
            && close(red.3, 0.15),
        "{rows:?}"
    );

    // The crop route (production service: the same worker) serves a JPEG.
    let id: i64 = state
        .db()
        .read(move |tx| {
            tx.query_row(
                "SELECT min(id) FROM faces WHERE media_id = ?1",
                [media],
                |r| r.get(0),
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    let req = browser_request("GET", &format!("/api/v1/faces/{id}/crop"))
        .header("x-gallery-dev-principal", "viewer")
        .body(Body::empty())
        .unwrap();
    let r = app.send(req).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    assert_eq!(r.header("content-type"), Some("image/jpeg"));
    assert_eq!(&r.body[..2], &[0xFF, 0xD8]);
    let etag = r.header("etag").unwrap().to_owned();
    let again = app
        .send(
            browser_request("GET", &format!("/api/v1/faces/{id}/crop"))
                .header("x-gallery-dev-principal", "viewer")
                .header("if-none-match", etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(again.status, StatusCode::NOT_MODIFIED);
}
