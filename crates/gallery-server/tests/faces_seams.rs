//! The faces package's seams in the server: reference faces registered as person-level
//! recognition seeds (and withdrawn on replacement and revocation), the "faces
//! detected" hook that seeds album-linked people per photo, and face models loaded
//! into a running server.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gallery_db::jobs::{self, JobContext, JobHandler};
use gallery_db::rusqlite::{self, params};
use gallery_faces::engine::fake::{FakeEngine, paint_face};
use gallery_faces::image::RgbImage;
use gallery_faces::pipeline::NoPixels;
use gallery_faces::{Faces, FacesSettings};
use gallery_library::roots::{RootKind, ensure_root};
use gallery_library::testing::MediaFixture;
use gallery_media::fixtures;
use gallery_server::phone_people::{
    self, AlbumSeedsJob, AlbumSeedsPayload, ReferenceFaceJob, ReferencePayload,
};
use gallery_server::testing::{TEST_NOW, TestApp};
use gallery_types::api::people::PersonLinkSource;
use gallery_types::{DeviceId, MediaId, PersonId};

fn app() -> TestApp {
    let app = TestApp::with_config(|c| {
        c.workers.media_worker_program = Some(env!("CARGO_BIN_EXE_gallery").into());
    });
    block(app.state().db().write(|tx| {
        tx.execute_batch(
            "INSERT INTO users (id, username, username_key, display_name, role, webauthn_user_id, created_at, updated_at) \
             VALUES (1, 'anna', 'anna', 'Anna', 'admin', zeroblob(16), 1, 1); \
             INSERT INTO devices (id, user_id, name, platform, public_key_jwk, jkt, scopes_json, created_at) \
             VALUES (1, 1, 'phone', 'ios', '{}', 'jkt-1', '[\"people\"]', 1); \
             INSERT INTO persons (id, name, name_key, created_at, updated_at) VALUES \
                 (1, 'Маша', 'маша', 1, 1), (2, 'Петя', 'петя', 1, 1);",
        )
        .map_err(gallery_db::Error::from)
    }));
    app
}

fn block<T>(f: impl std::future::Future<Output = Result<T, gallery_db::Error>>) -> T {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(f)).unwrap()
}

async fn count(app: &TestApp, sql: &'static str) -> i64 {
    app.state()
        .db()
        .read(move |tx| {
            tx.query_row(sql, [], |r| r.get(0))
                .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap()
}

/// Claims the queued job `(kind, key)` and runs it through `handler`.
async fn run<H: JobHandler>(app: &TestApp, handler: &H, key: &str) {
    let key = key.to_owned();
    let k2 = key.clone();
    app.state()
        .db()
        .write(move |tx| {
            tx.execute(
                "UPDATE jobs SET priority = 1000, run_after = ?3 WHERE kind = ?1 AND key = ?2",
                params![H::KIND, k2, TEST_NOW],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    let job = app
        .state()
        .db()
        .write(|tx| jobs::claim(tx, H::KIND, "test", Duration::from_secs(600), TEST_NOW))
        .await
        .unwrap()
        .expect("job queued");
    assert_eq!(job.key, key);
    let payload: H::Payload = serde_json::from_value(job.payload.clone()).unwrap();
    let ctx = JobContext::new(app.state().db().clone(), job.clone(), app.state().clock());
    handler.run(ctx.clone(), payload).await.unwrap();
    if !ctx.is_completed() {
        // As the engine does for a handler that returns `Ok` without completing.
        app.state()
            .db()
            .write(move |tx| jobs::complete(tx, &job, TEST_NOW))
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reference_faces_become_person_seeds_and_are_withdrawn() {
    let app = app();
    let state = app.state();
    let mut img = RgbImage::new(320, 240);
    paint_face(&mut img, 100, 60, 120, [240, 20, 20]);
    let jpeg = fixtures::jpeg(&img, 95);
    let id = phone_people::store_reference_face(
        state,
        DeviceId(1),
        PersonId(1),
        PersonLinkSource::Contact,
        "C-1",
        &jpeg,
    )
    .await
    .unwrap();
    let faces = Faces::new(
        state.db().clone(),
        FacesSettings::default(),
        Some(Arc::new(FakeEngine::new())),
        Arc::new(NoPixels),
        "",
        "",
    );
    run(
        &app,
        &ReferenceFaceJob::new(faces.clone(), state.ingest().clone()),
        &format!("ref:{id}"),
    )
    .await;
    let _ = ReferencePayload { id };
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM person_references WHERE person_id = 1 AND external_id = 'C-1' AND device_id = 1"
        )
        .await,
        1
    );
    // The person is marked for the recognition pass.
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM face_index_dirty WHERE person_id = 1"
        )
        .await,
        1
    );

    // A new image for the contact withdraws the seed until it is embedded again.
    let mut img2 = RgbImage::new(320, 240);
    paint_face(&mut img2, 90, 50, 120, [20, 20, 240]);
    phone_people::store_reference_face(
        state,
        DeviceId(1),
        PersonId(2),
        PersonLinkSource::Contact,
        "C-1",
        &fixtures::jpeg(&img2, 95),
    )
    .await
    .unwrap();
    assert_eq!(
        count(&app, "SELECT count(*) FROM person_references").await,
        0
    );
    run(
        &app,
        &ReferenceFaceJob::new(faces, state.ingest().clone()),
        &format!("ref:{id}"),
    )
    .await;
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM person_references WHERE person_id = 2"
        )
        .await,
        1
    );

    // Revocation withdraws the device's seeds.
    phone_people::forget_device(state, DeviceId(1))
        .await
        .unwrap();
    assert_eq!(
        count(&app, "SELECT count(*) FROM person_references").await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn detected_faces_seed_album_people_per_photo() {
    let app = app();
    let state = app.state();
    let root = state.config().library.roots[0].clone();
    let (linked, unlinked): (MediaId, MediaId) = state
        .db()
        .write(move |tx| -> Result<_, gallery_db::Error> {
            let root_id = ensure_root(tx, Path::new(&root), RootKind::Library, TEST_NOW).unwrap();
            let a = MediaFixture::new(root_id, "a.jpg").insert(tx, TEST_NOW).unwrap();
            let b = MediaFixture::new(root_id, "b.jpg").insert(tx, TEST_NOW).unwrap();
            for (local, m) in [("L-A", a), ("L-B", b)] {
                tx.execute(
                    "INSERT INTO asset_links (device_id, local_id, variant, media_id, created_at, updated_at) \
                     VALUES (1, ?1, 'original', ?2, 1, 1)",
                    params![local, m],
                )?;
            }
            tx.execute(
                "INSERT INTO sync_albums (device_id, album_key, name, updated_at) VALUES (1, 'id:ALB', 'Маша', 1)",
                [],
            )?;
            tx.execute(
                "INSERT INTO asset_link_albums (device_id, local_id, album_key, created_at) VALUES (1, 'L-A', 'id:ALB', 1)",
                [],
            )?;
            tx.execute(
                "INSERT INTO person_links (person_id, source, external_id, device_id, label, created_at) \
                 VALUES (1, 'album', 'ALB', 1, 'Маша', 1)",
                [],
            )?;
            for m in [a, b] {
                tx.execute(
                    "INSERT INTO faces (media_id, box_x, box_y, box_w, box_h, state, source, created_at, updated_at) \
                     VALUES (?1, 0.1, 0.1, 0.2, 0.2, 'detected', 'detector', 1, 1)",
                    [m],
                )?;
            }
            Ok((a, b))
        })
        .await
        .unwrap();
    // The hook (as the faces pipeline calls it inside the scan's transaction).
    let hook = phone_people::album_seeds_hook();
    state
        .db()
        .write(move |tx| -> Result<(), gallery_faces::Error> {
            hook(tx, linked, TEST_NOW)?;
            hook(tx, unlinked, TEST_NOW)?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM jobs WHERE kind = 'phone_album_seeds'"
        )
        .await,
        1,
        "only the photo in a linked album"
    );
    run(&app, &AlbumSeedsJob, &format!("media:{linked}")).await;
    let _ = AlbumSeedsPayload::default();
    let rows: Vec<(i64, Option<i64>, String)> = state
        .db()
        .read(|tx| {
            tx.prepare("SELECT media_id, person_id, state FROM faces ORDER BY media_id")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(rows[0], (linked.0, Some(1), "confirmed".into()));
    assert_eq!(rows[1], (unlinked.0, None, "detected".into()));
    // A per-photo run does not reschedule the periodic sweep.
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM jobs WHERE kind = 'phone_album_seeds' AND state = 'queued'"
        )
        .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn models_loaded_while_running_are_reported_and_resume_waiting_work() {
    let app = app();
    let state = app.state();
    assert!(state.faces().engine().is_none(), "no model files in tests");
    // A reference face waiting for models.
    let mut img = RgbImage::new(320, 240);
    paint_face(&mut img, 100, 60, 120, [240, 20, 20]);
    let id = phone_people::store_reference_face(
        state,
        DeviceId(1),
        PersonId(1),
        PersonLinkSource::Contact,
        "C-1",
        &fixtures::jpeg(&img, 95),
    )
    .await
    .unwrap();
    // Its job completes without work while no engine is loaded (never fails).
    run(
        &app,
        &ReferenceFaceJob::new(state.faces().clone(), state.ingest().clone()),
        &format!("ref:{id}"),
    )
    .await;
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM reference_faces WHERE state = 'pending'"
        )
        .await,
        1
    );
    let st = state.faces().status().await.unwrap();
    assert!(!st.engine_loaded && st.loaded.is_none());

    let (d, r) = (
        state.config().faces.detector.clone(),
        state.config().faces.recognizer.clone(),
    );
    gallery_server::faces_setup::activate_engine(state, Arc::new(FakeEngine::with_ids(&d, &r)))
        .await;
    assert!(state.faces().engine().is_some());
    let st = state.faces().status().await.unwrap();
    assert!(st.engine_loaded);
    let loaded = st.loaded.unwrap();
    assert_eq!((loaded.detector, loaded.recognizer), (d, r));
    // The waiting work is queued again: the backfill and the reference face.
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM jobs WHERE kind = 'faces-backfill' AND state = 'queued'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM jobs WHERE kind = 'phone_reference_face' AND state = 'queued'"
        )
        .await,
        1
    );
    // The watcher returns at once when an engine is loaded.
    tokio::time::timeout(
        Duration::from_secs(5),
        gallery_server::faces_setup::watch_models(state.clone(), Duration::from_millis(10)),
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_model_watcher_retries_a_failed_load() {
    use gallery_server::faces_setup::{ModelLoad, watch_models_with};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let app = app();
    let state = app.state();
    assert!(state.faces().engine().is_none());
    let dir = gallery_server::faces_setup::models_dir(state.config());
    std::fs::create_dir_all(&dir).unwrap();
    let (d, r) = (
        state.config().faces.detector.clone(),
        state.config().faces.recognizer.clone(),
    );
    let paths: Vec<std::path::PathBuf> = [&d, &r]
        .into_iter()
        .map(|id| gallery_faces::models::path_in(&dir, gallery_faces::models::find(id).unwrap()))
        .collect();
    for p in &paths {
        std::fs::write(p, b"model").unwrap();
    }
    // The same, unchanged files: unverifiable once, then failing to load once, then
    // loadable. Every failure is retried.
    let attempts = Arc::new(AtomicUsize::new(0));
    let a = attempts.clone();
    let load = move || match a.fetch_add(1, Ordering::SeqCst) {
        0 => ModelLoad::Unverified,
        1 => ModelLoad::Failed,
        _ => ModelLoad::Loaded(Arc::new(FakeEngine::with_ids(&d, &r))),
    };
    tokio::time::timeout(
        Duration::from_secs(10),
        watch_models_with(state.clone(), Duration::from_millis(5), paths, load),
    )
    .await
    .expect("the watcher loads the models after failed attempts");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert!(state.faces().engine().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn purging_a_seed_face_schedules_the_recognition_pass() {
    let app = app();
    let state = app.state();
    let root = state.config().library.roots[0].clone();
    std::fs::create_dir_all(&root).unwrap();
    let ids: Vec<MediaId> = block(state.db().write(move |tx| {
        let root_id = ensure_root(tx, &root, RootKind::Library, TEST_NOW).unwrap();
        let mut out = Vec::new();
        for (name, trashed) in [("seed.jpg", true), ("plain.jpg", true)] {
            let mut f = MediaFixture::new(root_id, name);
            f.trashed_at = trashed.then_some(TEST_NOW);
            out.push(f.insert(tx, TEST_NOW).unwrap());
        }
        tx.execute(
            "INSERT INTO faces (media_id, box_x, box_y, box_w, box_h, person_id, state, source, \
                 created_at, updated_at) \
             VALUES (?1, 0.1, 0.1, 0.2, 0.2, 1, 'confirmed', 'manual', 1, 1)",
            [out[0]],
        )?;
        Ok(out)
    }));
    let index_jobs = "SELECT count(*) FROM jobs WHERE kind = 'faces-index' AND state = 'queued'";
    block(state.db().write(|tx| {
        tx.execute("DELETE FROM jobs WHERE kind = 'faces-index'", [])
            .map_err(gallery_db::Error::from)
    }));
    // Purging media without seed faces schedules nothing.
    let r = state
        .library()
        .purge(
            gallery_types::api::MediaSelection {
                media: vec![ids[1]],
            },
            gallery_types::Visibility::All,
            TEST_NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.affected, 1);
    assert_eq!(count(&app, index_jobs).await, 0);
    // Purging the seed's photo marks Маша dirty and schedules the pass.
    let r = state
        .library()
        .purge(
            gallery_types::api::MediaSelection {
                media: vec![ids[0]],
            },
            gallery_types::Visibility::All,
            TEST_NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.affected, 1);
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM face_index_dirty WHERE person_id = 1"
        )
        .await,
        1
    );
    assert_eq!(count(&app, index_jobs).await, 1);
}

#[test]
fn apple_people_import_command_reports_and_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(tmp.path()).unwrap();
    let config = gallery_server::config::Config::for_tests(&dir);
    std::fs::create_dir_all(&config.paths.data_dir).unwrap();
    // A generated library: one photo linked from a phone with a cloud id.
    let db = gallery_db::Db::open(
        &gallery_db::DbOptions::new(config.paths.database()),
        &gallery_server::migrations(),
        TEST_NOW,
    )
    .unwrap();
    let root = config.library.roots[0].clone();
    std::fs::create_dir_all(&root).unwrap();
    db.write_blocking(move |tx| -> Result<(), gallery_db::Error> {
        tx.execute_batch(
            "INSERT INTO users (id, username, username_key, display_name, role, webauthn_user_id, created_at, updated_at) \
             VALUES (1, 'anna', 'anna', 'Anna', 'admin', zeroblob(16), 1, 1); \
             INSERT INTO devices (id, user_id, name, platform, public_key_jwk, jkt, scopes_json, created_at) \
             VALUES (1, 1, 'phone', 'ios', '{}', 'jkt-1', '[\"sync\"]', 1);",
        )?;
        let root_id = ensure_root(tx, &root, RootKind::Library, TEST_NOW).unwrap();
        let m = MediaFixture::new(root_id, "IMG_1.JPG").insert(tx, TEST_NOW).unwrap();
        tx.execute(
            "INSERT INTO asset_links (device_id, local_id, variant, cloud_id, media_id, created_at, updated_at) \
             VALUES (1, 'X/L0/001', 'original', 'G-1:001:x', ?1, 1, 1)",
            [m],
        )?;
        Ok(())
    })
    .unwrap();
    drop(db);
    let export = dir.join("people.json");
    std::fs::write(
        &export,
        serde_json::to_vec(&serde_json::json!({
            "format": "gallery-apple-people/v0-experimental",
            "schema": {},
            "persons": [{"uuid": "P-1", "name": "Мария", "faces": [
                {"asset_uuid": "MAC-1", "cloud_guid": "G-1", "center_x": 0.5, "center_y": 0.5, "size": 0.1},
                {"asset_uuid": "MAC-2", "cloud_guid": "G-2", "original_filename": "IMG_2.JPG"}
            ]}]
        }))
        .unwrap(),
    )
    .unwrap();
    let run = |dry_run: bool| {
        let mut out = Vec::new();
        gallery_server::faces_setup::run_apple_people(
            &config,
            gallery_server::cli::ApplePeopleCommand::Import {
                export: export.clone(),
                dry_run,
                match_filename: false,
                y_origin_top: false,
            },
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    };
    let dry = run(true);
    assert!(
        dry.contains("dry run") && dry.contains("would be created"),
        "{dry}"
    );
    assert!(
        dry.contains("unmatched assets: 1") && dry.contains("MAC-2"),
        "{dry}"
    );
    let real = run(false);
    assert!(
        real.contains("created") && real.contains("inserted 1"),
        "{real}"
    );
    let again = run(false);
    assert!(
        again.contains("linked (apple link)") && again.contains("unchanged 1"),
        "{again}"
    );
    // A wrong format is refused.
    std::fs::write(&export, b"{\"format\": \"v1\", \"persons\": []}").unwrap();
    let mut out = Vec::new();
    assert!(
        gallery_server::faces_setup::run_apple_people(
            &config,
            gallery_server::cli::ApplePeopleCommand::Import {
                export: export.clone(),
                dry_run: true,
                match_filename: false,
                y_origin_top: false,
            },
            &mut out,
        )
        .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn merging_people_keeps_their_reference_faces() {
    let app = app();
    let state = app.state();
    let mut img = RgbImage::new(320, 240);
    paint_face(&mut img, 100, 60, 120, [240, 20, 20]);
    let id = phone_people::store_reference_face(
        state,
        DeviceId(1),
        PersonId(1),
        PersonLinkSource::Contact,
        "C-1",
        &fixtures::jpeg(&img, 95),
    )
    .await
    .unwrap();
    let faces = Faces::new(
        state.db().clone(),
        FacesSettings::default(),
        Some(Arc::new(FakeEngine::new())),
        Arc::new(NoPixels),
        "",
        "",
    );
    run(
        &app,
        &ReferenceFaceJob::new(faces, state.ingest().clone()),
        &format!("ref:{id}"),
    )
    .await;
    let request = gallery_server::testing::browser_request("POST", "/api/v1/people/merge")
        .header("x-gallery-dev-principal", "editor")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            serde_json::to_vec(&serde_json::json!({"people": [1], "into": 2})).unwrap(),
        ))
        .unwrap();
    let r = app.send(request).await;
    assert!(
        r.status.is_success(),
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM reference_faces WHERE person_id = 2"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM person_references WHERE person_id = 2"
        )
        .await,
        1
    );
    // A failed merge moves nothing.
    let request = gallery_server::testing::browser_request("POST", "/api/v1/people/merge")
        .header("x-gallery-dev-principal", "editor")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            serde_json::to_vec(&serde_json::json!({"people": [2, 9], "into": 9})).unwrap(),
        ))
        .unwrap();
    assert!(!app.send(request).await.status.is_success());
    assert_eq!(
        count(
            &app,
            "SELECT count(*) FROM reference_faces WHERE person_id = 2"
        )
        .await,
        1
    );
}
