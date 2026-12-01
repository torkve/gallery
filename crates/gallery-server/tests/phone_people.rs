//! Phone people glue (`gallery_server::phone_people`): reference faces embedded by the
//! `phone_reference_face` job through the media worker and a face engine, contact
//! match proposals, album → person seeds; and the periodic `geo_sweep` job.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gallery_db::jobs::{self, JobContext, JobHandler};
use gallery_db::rusqlite::{self, params};
use gallery_faces::engine::fake::{FAKE_RECOGNIZER, FakeEngine, paint_face};
use gallery_faces::image::RgbImage;
use gallery_faces::pipeline::NoPixels;
use gallery_faces::{Faces, FacesSettings};
use gallery_library::roots::{RootKind, ensure_root};
use gallery_library::testing::MediaFixture;
use gallery_media::fixtures;
use gallery_server::phone_people::{
    self, ReferenceFaceJob, ReferencePayload, Scope, matches_in, seed_albums,
};
use gallery_server::testing::{TEST_NOW, TestApp};
use gallery_types::api::people::PersonLinkSource;
use gallery_types::{DeviceId, PersonId};

fn app() -> TestApp {
    let app = TestApp::with_config(|c| {
        c.workers.media_worker_program = Some(env!("CARGO_BIN_EXE_gallery").into());
    });
    app.state()
        .db()
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO users (id, username, username_key, display_name, role, webauthn_user_id, created_at, updated_at) \
                 VALUES (1, 'anna', 'anna', 'Anna', 'admin', zeroblob(16), 1, 1); \
                 INSERT INTO devices (id, user_id, name, platform, public_key_jwk, jkt, scopes_json, created_at) \
                 VALUES (1, 1, 'phone', 'ios', '{}', 'jkt-1', '[\"people\"]', 1); \
                 INSERT INTO persons (id, name, name_key, created_at, updated_at) VALUES \
                     (1, 'Маша', 'маша', 1, 1), (2, 'Петя', 'петя', 1, 1);",
            )
            .map_err(gallery_db::Error::from)
        })
        .await_blocking();
    app
}

trait Blocking {
    fn await_blocking(self);
}

impl<F: std::future::Future<Output = Result<(), gallery_db::Error>>> Blocking for F {
    fn await_blocking(self) {
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(self)).unwrap();
    }
}

fn face_jpeg(colour: [u8; 3]) -> Vec<u8> {
    let mut img = RgbImage::new(320, 240);
    paint_face(&mut img, 100, 60, 120, colour);
    fixtures::jpeg(&img, 95)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reference_face_is_embedded_and_matched() {
    let app = app();
    let state = app.state();
    let jpeg = face_jpeg([240, 20, 20]);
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
    // Replacing keeps the id (keyed by device + contact).
    let id2 = phone_people::store_reference_face(
        state,
        DeviceId(1),
        PersonId(1),
        PersonLinkSource::Contact,
        "C-1",
        &jpeg,
    )
    .await
    .unwrap();
    assert_eq!(id, id2);
    let faces = Faces::new(
        state.db().clone(),
        FacesSettings::default(),
        Some(Arc::new(FakeEngine::new())),
        Arc::new(NoPixels),
        "",
        "",
    );
    let handler = ReferenceFaceJob::new(faces, state.ingest().clone());
    let job = state
        .db()
        .write(|tx| {
            jobs::claim(
                tx,
                phone_people::REFERENCE_FACE_KIND,
                "test",
                Duration::from_secs(600),
                TEST_NOW,
            )
        })
        .await
        .unwrap()
        .expect("a reference face job is queued");
    let ctx = JobContext::new(state.db().clone(), job, state.clock());
    handler
        .run(ctx.clone(), ReferencePayload { id })
        .await
        .unwrap();
    assert!(ctx.is_completed());
    let (st, err, vec): (String, Option<String>, Option<Vec<u8>>) = state
        .db()
        .read(move |tx| {
            tx.query_row(
                "SELECT state, error, vec FROM reference_faces WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(st, "embedded", "{err:?}");
    let vec = vec.unwrap();

    // A confirmed library face of person 2 with the same embedding: proposed for the
    // contact (person 2 has no contact link on the device). Person 1's own link
    // does not matter: proposals name the best-matching person.
    let root = state.config().library.roots[0].clone();
    let matches = state
        .db()
        .write(move |tx| -> Result<_, gallery_db::Error> {
            let root_id = ensure_root(tx, &root, RootKind::Library, TEST_NOW).unwrap();
            let m = MediaFixture::new(root_id, "a.jpg").insert(tx, TEST_NOW).unwrap();
            tx.execute(
                "INSERT INTO faces (id, media_id, box_x, box_y, box_w, box_h, person_id, state, source, created_at, updated_at) \
                 VALUES (50, ?1, 0.1, 0.1, 0.2, 0.2, 2, 'confirmed', 'manual', 1, 1)",
                [m],
            )?;
            tx.execute(
                "INSERT INTO face_embeddings (face_id, model_id, dim, vec, created_at) VALUES (50, ?1, ?2, ?3, 1)",
                params![FAKE_RECOGNIZER, i64::try_from(vec.len() / 4).unwrap(), vec],
            )?;
            let found = matches_in(tx, Scope::Device(DeviceId(1)), FAKE_RECOGNIZER, 0.5)?;
            tx.execute(
                "INSERT INTO person_links (person_id, source, external_id, device_id, created_at) \
                 VALUES (2, 'contact', 'C-9', 1, 1)",
                [],
            )?;
            let after_link = matches_in(tx, Scope::Device(DeviceId(1)), FAKE_RECOGNIZER, 0.5)?;
            let other_device = matches_in(tx, Scope::Device(DeviceId(7)), FAKE_RECOGNIZER, 0.5)?;
            Ok((found, after_link, other_device))
        })
        .await
        .unwrap();
    assert_eq!(matches.0.len(), 1);
    assert_eq!(matches.0[0].person_id, PersonId(2));
    assert_eq!(matches.0[0].external_id, "C-1");
    assert!(matches.0[0].score > 0.99);
    assert!(matches.1.is_empty(), "person 2 is linked to a contact now");
    assert!(
        matches.2.is_empty(),
        "never another device's reference faces"
    );

    // Revocation removes rows and files.
    phone_people::forget_device(state, DeviceId(1))
        .await
        .unwrap();
    let dir = phone_people::companions_dir(state).join("reference-faces/1");
    assert_eq!(std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn album_link_confirms_single_faces() {
    let app = app();
    let state = app.state();
    let root = state.config().library.roots[0].clone();
    let (single, double, foreign, hidden) = state
        .db()
        .write(move |tx| -> Result<_, gallery_db::Error> {
            let root_id = ensure_root(tx, Path::new(&root), RootKind::Library, TEST_NOW).unwrap();
            let mut ids = Vec::new();
            for (i, name) in ["s.jpg", "d.jpg", "f.jpg", "h.jpg"].iter().enumerate() {
                let m = MediaFixture::new(root_id, *name).insert(tx, TEST_NOW).unwrap();
                tx.execute(
                    "INSERT INTO asset_links (device_id, local_id, variant, media_id, created_at, updated_at) \
                     VALUES (1, ?1, 'original', ?2, 1, 1)",
                    params![format!("L{i}"), m],
                )?;
                ids.push(m);
            }
            tx.execute(
                "INSERT INTO sync_albums (device_id, album_key, name, updated_at) VALUES (1, 'id:ALB', 'Маша', 1)",
                [],
            )?;
            for i in 0..4 {
                tx.execute(
                    "INSERT INTO asset_link_albums (device_id, local_id, album_key, created_at) VALUES (1, ?1, 'id:ALB', 1)",
                    [format!("L{i}")],
                )?;
            }
            let face = |id: i64, m, person: Option<i64>, state: &str| -> rusqlite::Result<usize> {
                tx.execute(
                    "INSERT INTO faces (id, media_id, box_x, box_y, box_w, box_h, person_id, state, source, created_at, updated_at) \
                     VALUES (?1, ?2, 0.1, 0.1, 0.2, 0.2, ?3, ?4, 'detector', 1, 1)",
                    params![id, m, person, state],
                )
            };
            face(1, ids[0], None, "detected")?;
            face(2, ids[1], None, "detected")?;
            face(3, ids[1], None, "detected")?;
            face(4, ids[2], Some(2), "confirmed")?;
            // A hidden photo with a single face: left out.
            face(5, ids[3], None, "detected")?;
            tx.execute("UPDATE media SET hidden = 1 WHERE id = ?1", [ids[3]])?;
            tx.execute(
                "INSERT INTO person_links (person_id, source, external_id, device_id, label, created_at) \
                 VALUES (1, 'album', 'ALB', 1, 'Маша', 1)",
                [],
            )?;
            Ok((ids[0], ids[1], ids[2], ids[3]))
        })
        .await
        .unwrap();
    let n = state
        .db()
        .write(|tx| -> Result<usize, gallery_faces::Error> { seed_albums(tx, TEST_NOW) })
        .await
        .unwrap();
    assert_eq!(n, 1);
    let rows: Vec<(i64, Option<i64>, String)> = state
        .db()
        .read(|tx| {
            tx.prepare("SELECT id, person_id, state FROM faces ORDER BY id")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(
        rows[0],
        (1, Some(1), "confirmed".into()),
        "single face of {single}"
    );
    assert_eq!(rows[1].2, "detected", "two faces on {double}: left alone");
    assert_eq!(
        rows[3],
        (4, Some(2), "confirmed".into()),
        "{foreign}: another person's confirmed face stays"
    );
    assert_eq!(
        rows[4],
        (5, None, "detected".into()),
        "{hidden}: a hidden photo is left out"
    );
    // Idempotent.
    let n = state
        .db()
        .write(|tx| -> Result<usize, gallery_faces::Error> { seed_albums(tx, TEST_NOW) })
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn geo_sweep_reschedules_itself() {
    let app = app();
    let state = app.state();
    gallery_server::sync_setup::startup(state, TEST_NOW)
        .await
        .unwrap();
    let engine = gallery_server::serve::register_job_handlers(state).unwrap();
    let day = gallery_server::sync_setup::GEO_SWEEP_EVERY;
    let later = TEST_NOW.saturating_add(day);
    let job = state
        .db()
        .write(move |tx| {
            jobs::claim(
                tx,
                gallery_server::sync_setup::GEO_SWEEP_KIND,
                "test",
                Duration::from_secs(600),
                later,
            )
        })
        .await
        .unwrap()
        .expect("the daily sweep is scheduled a day after start-up");
    engine.dispatch(job).await.unwrap();
    let (state_s, run_after): (String, i64) = state
        .db()
        .read(|tx| {
            tx.query_row(
                "SELECT state, run_after FROM jobs WHERE kind = 'geo_sweep'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(state_s, "queued");
    assert!(run_after > TEST_NOW.as_unix_ms(), "{run_after}");
    assert_eq!(
        <gallery_server::sync_setup::GeoSweepJob as JobHandler>::KIND,
        "geo_sweep"
    );
}
