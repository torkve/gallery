//! Cluster operations (faces of a cluster, assign, dismiss/restore), person faces,
//! person-level reference embeddings as recognition seeds, the engine slot (models
//! loaded at run time, backfill of kept faces), the "faces detected" hook, and the
//! experimental Apple People import — on a real database with the fake engine.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::*;
use gallery_faces::apple::{self, MatchKey, Options, PersonOutcome, Skip};
use gallery_faces::engine::fake::{FAKE_DETECTOR, FAKE_RECOGNIZER, FakeEngine};
use gallery_faces::references::{self, NewReference, ReferenceKey, ScoreOptions};
use gallery_faces::{Error, Faces, FacesSettings, Thresholds};
use gallery_types::api::people::MergePeopleRequest;
use gallery_types::{DeviceId, FaceClusterId, FaceId, FaceState, MediaId, PersonId};

async fn one_face(env: &Env, colour: [u8; 3]) -> FaceId {
    let m = env.photo(picture(&[(200, 200, colour)])).await;
    env.scan(m).await;
    env.faces_of(m).await[0].id
}

async fn cluster_of(env: &Env, face: FaceId) -> Option<i64> {
    env.query(move |c| {
        c.query_row("SELECT cluster_id FROM faces WHERE id = ?1", [face], |r| {
            r.get(0)
        })
    })
    .await
}

/// The fake engine's embedding of a face painted in `colour`.
fn embedding(env: &Env, colour: [u8; 3]) -> Vec<f32> {
    let a = gallery_faces::pipeline::analyze(
        env.engine.as_ref(),
        &picture(&[(200, 200, colour)]),
        &[],
        &env.settings,
    )
    .unwrap();
    a.detections[0].embedding.clone()
}

async fn device(env: &Env, id: i64) {
    env.db
        .write(move |tx| {
            tx.execute_batch(&format!(
                "INSERT OR IGNORE INTO users (id, username, username_key, display_name, role, webauthn_user_id, created_at, updated_at)
                 VALUES (1, 'anna', 'anna', 'Anna', 'admin', zeroblob(16), 1, 1);
                 INSERT INTO devices (id, user_id, name, platform, public_key_jwk, jkt, scopes_json, created_at)
                 VALUES ({id}, 1, 'phone', 'ios', '{{}}', 'jkt-{id}', '[\"people\"]', 1);"
            ))
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
}

async fn register(env: &Env, person: PersonId, dev: i64, contact: &str, v: Vec<f32>) {
    let r = NewReference {
        person,
        key: ReferenceKey::contact(DeviceId(dev), contact),
        model_id: FAKE_RECOGNIZER.into(),
        embedding: v,
        quality: Some(0.9),
    };
    env.db
        .write(move |tx| references::register(tx, &r, NOW))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn cluster_faces_assign_dismiss_and_restore() {
    let env = Env::new().await;
    let mut blues = Vec::new();
    for _ in 0..4 {
        blues.push(one_face(&env, BLUE).await);
    }
    env.index().await;
    let label = FaceClusterId(cluster_of(&env, blues[0]).await.unwrap());

    // Faces of the cluster, paged.
    let p1 = env.faces().cluster_faces(label, 3, None).await.unwrap();
    assert_eq!(p1.items.len(), 3);
    let p2 = env
        .faces()
        .cluster_faces(label, 3, p1.next.clone())
        .await
        .unwrap();
    assert_eq!(p2.items.len(), 1);
    assert!(p2.next.is_none());
    let mut all: Vec<FaceId> = p1.items.iter().chain(&p2.items).map(|f| f.id).collect();
    all.sort();
    assert_eq!(all, blues);
    assert!(matches!(
        env.faces().cluster_faces(FaceClusterId(999), 3, None).await,
        Err(Error::NotFound("cluster"))
    ));

    // Dismiss: out of the cluster list, and the next passes do not cluster them again.
    let d = env.faces().dismiss_cluster(label, NOW).await.unwrap();
    assert_eq!(d.faces, 4);
    assert!(
        env.faces()
            .clusters(10, None)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    env.exec("UPDATE faces SET indexed = 0").await;
    env.index().await;
    assert!(
        env.faces()
            .clusters(10, None)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    assert_eq!(cluster_of(&env, blues[0]).await, None);
    // A new similar face does not pull them back.
    let fifth = one_face(&env, BLUE).await;
    env.index().await;
    assert_eq!(cluster_of(&env, fifth).await, None);

    // Restore: the same label again, kept by the next pass.
    let r = env.faces().restore_cluster(label, NOW).await.unwrap();
    assert_eq!(r.faces, 4);
    env.index().await;
    for f in &blues {
        assert_eq!(cluster_of(&env, *f).await, Some(label.0));
    }
    assert!(matches!(
        env.faces().restore_cluster(label, NOW).await,
        Err(Error::NotFound(_))
    ));

    // Assign the cluster to an existing person; a face rejected for her is skipped.
    let ann = env.person("Ann").await;
    env.db
        .write({
            let f = blues[0];
            move |tx| {
                tx.execute(
                    "INSERT INTO face_rejections (face_id, person_id, created_at) VALUES (?1, ?2, 0)",
                    rusqlite::params![f, ann],
                )
                .map_err(gallery_db::Error::from)
            }
        })
        .await
        .unwrap();
    let members = env
        .faces()
        .cluster_faces(label, 100, None)
        .await
        .unwrap()
        .items
        .len() as u64;
    let a = env.faces().assign_cluster(label, ann, NOW).await.unwrap();
    assert_eq!(a.skipped_rejected, 1);
    assert_eq!(a.assigned, members - 1);
    assert_eq!(a.person.face_count, members - 1);
    let f = env
        .faces()
        .face(blues[0], gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Detected, None));
    let f = env
        .faces()
        .face(blues[1], gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Confirmed, Some(ann)));
    assert!(matches!(
        env.faces().assign_cluster(label, PersonId(999), NOW).await,
        Err(Error::NotFound("person"))
    ));

    // The person's faces, newest first, filterable by state.
    let page = env.faces().person_faces(ann, None, 2, None).await.unwrap();
    assert_eq!(page.items.len(), 2);
    assert!(page.items[0].id > page.items[1].id);
    let rest = env
        .faces()
        .person_faces(ann, None, 100, page.next.clone())
        .await
        .unwrap();
    assert_eq!(page.items.len() + rest.items.len(), (members - 1) as usize);
    let suggested = env
        .faces()
        .person_faces(ann, Some(FaceState::Suggested), 100, None)
        .await
        .unwrap();
    assert!(
        suggested
            .items
            .iter()
            .all(|f| f.state == FaceState::Suggested)
    );
    assert!(matches!(
        env.faces()
            .person_faces(ann, Some(FaceState::Rejected), 10, None)
            .await,
        Err(Error::Invalid { field: "state", .. })
    ));
    assert!(matches!(
        env.faces()
            .person_faces(PersonId(999), None, 10, None)
            .await,
        Err(Error::NotFound("person"))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pass_loaded_before_a_dismissal_does_not_undo_it() {
    let env = Env::new().await;
    let mut blues = Vec::new();
    for _ in 0..4 {
        blues.push(one_face(&env, BLUE).await);
    }
    env.index().await;
    let label = FaceClusterId(cluster_of(&env, blues[0]).await.unwrap());
    // A pass reads the faces (all re-evaluated), then the user dismisses the cluster.
    let settings = env.settings.clone();
    let data = env
        .db
        .read(|c| gallery_faces::index::load(c, FAKE_RECOGNIZER))
        .await
        .unwrap();
    let mut data = data;
    data.reset = true;
    let outcome = gallery_faces::index::compute(&data, &settings);
    env.faces().dismiss_cluster(label, NOW).await.unwrap();
    let later = gallery_types::Timestamp::from_unix_ms(NOW.as_unix_ms() + 1000);
    env.db
        .write(move |tx| gallery_faces::index::write_updates(tx, &outcome.updates, later))
        .await
        .unwrap();
    for f in &blues {
        assert_eq!(cluster_of(&env, *f).await, None);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn references_suggest_never_auto_confirm_and_withdraw() {
    let settings = FacesSettings {
        thresholds: Thresholds {
            match_threshold: 0.42,
            auto_confirm_threshold: Some(0.9),
            cluster_threshold: 0.48,
        },
        ..FacesSettings::default()
    };
    let env = Env::with(settings, Arc::new(FakeEngine::new())).await;
    device(&env, 1).await;
    let ann = env.person("Ann").await;
    let face = one_face(&env, RED).await;
    env.index().await;
    assert_eq!(
        env.faces()
            .face(face, gallery_types::Visibility::All)
            .await
            .unwrap()
            .state,
        FaceState::Detected
    );

    // A reference of the same colour: a suggestion (never an automatic confirmation,
    // although the similarity is far above `auto_confirm_threshold`), also on later passes.
    register(&env, ann, 1, "C-1", embedding(&env, RED)).await;
    env.index().await;
    let f = env
        .faces()
        .face(face, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Suggested, Some(ann)));
    assert!(f.score.unwrap() > 0.95);
    env.index().await;
    assert_eq!(
        env.faces()
            .face(face, gallery_types::Visibility::All)
            .await
            .unwrap()
            .state,
        FaceState::Suggested
    );

    // Scoring an unlinked embedding against all people (excluding a reference itself).
    let found = env
        .db
        .read({
            let v = embedding(&env, RED);
            move |c| {
                let all = references::score(c, FAKE_RECOGNIZER, &v, &ScoreOptions::default())?;
                let without = references::score(
                    c,
                    FAKE_RECOGNIZER,
                    &v,
                    &ScoreOptions {
                        exclude: Some(ReferenceKey::contact(DeviceId(1), "C-1")),
                        ..ScoreOptions::default()
                    },
                )?;
                Ok::<_, Error>((all, without))
            }
        })
        .await
        .unwrap();
    assert_eq!(found.0.first().map(|p| p.0), Some(ann));
    assert!(found.1.is_empty(), "{:?}", found.1);

    // Removing the reference withdraws the suggestion that rested only on it.
    let removed = env
        .db
        .write(|tx| references::remove(tx, &ReferenceKey::contact(DeviceId(1), "C-1"), NOW))
        .await
        .unwrap();
    assert!(removed);
    env.index().await;
    let f = env
        .faces()
        .face(face, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Detected, None));

    // A revoked owner's references are ignored; forgetting the device deletes them.
    register(&env, ann, 1, "C-1", embedding(&env, RED)).await;
    env.index().await;
    assert_eq!(
        env.faces()
            .face(face, gallery_types::Visibility::All)
            .await
            .unwrap()
            .state,
        FaceState::Suggested
    );
    env.exec("UPDATE devices SET revoked_at = 5 WHERE id = 1")
        .await;
    let n = env
        .db
        .write(|tx| references::remove_device(tx, DeviceId(1), NOW))
        .await
        .unwrap();
    assert_eq!(n, 1);
    env.index().await;
    assert_eq!(
        env.faces()
            .face(face, gallery_types::Visibility::All)
            .await
            .unwrap()
            .state,
        FaceState::Detected
    );

    // References of another recogniser are ignored.
    env.exec("UPDATE devices SET revoked_at = NULL WHERE id = 1")
        .await;
    let other = NewReference {
        person: ann,
        key: ReferenceKey::contact(DeviceId(1), "C-2"),
        model_id: "another-model".into(),
        embedding: embedding(&env, RED),
        quality: None,
    };
    env.db
        .write(move |tx| references::register(tx, &other, NOW))
        .await
        .unwrap();
    env.index().await;
    assert_eq!(
        env.faces()
            .face(face, gallery_types::Visibility::All)
            .await
            .unwrap()
            .state,
        FaceState::Detected
    );
    // Invalid input.
    let bad = NewReference {
        person: ann,
        key: ReferenceKey::contact(DeviceId(1), ""),
        model_id: FAKE_RECOGNIZER.into(),
        embedding: vec![1.0],
        quality: None,
    };
    assert!(matches!(
        env.db
            .write(move |tx| references::register(tx, &bad, NOW))
            .await,
        Err(Error::Invalid { .. })
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn references_follow_merges_and_moving_contacts() {
    let env = Env::new().await;
    device(&env, 1).await;
    let ann = env.person("Ann").await;
    let bob = env.person("Bob").await;
    let face = one_face(&env, RED).await;
    register(&env, bob, 1, "C-1", embedding(&env, RED)).await;
    env.index().await;
    assert_eq!(
        env.faces()
            .face(face, gallery_types::Visibility::All)
            .await
            .unwrap()
            .person_id,
        Some(bob)
    );
    // The same contact re-registered for another person moves the suggestion.
    register(&env, ann, 1, "C-1", embedding(&env, RED)).await;
    env.index().await;
    assert_eq!(
        env.faces()
            .face(face, gallery_types::Visibility::All)
            .await
            .unwrap()
            .person_id,
        Some(ann)
    );
    // Merging moves the reference to the surviving person.
    env.faces()
        .merge_people(
            MergePeopleRequest {
                people: vec![ann],
                into: bob,
            },
            NOW,
        )
        .await
        .unwrap();
    let refs = env
        .db
        .read(move |c| references::of_person(c, bob))
        .await
        .unwrap();
    assert_eq!(refs.len(), 1);
    env.index().await;
    let f = env
        .faces()
        .face(face, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Suggested, Some(bob)));
}

#[tokio::test(flavor = "multi_thread")]
async fn models_loaded_at_run_time_are_used_and_backfill_kept_faces() {
    let env = Env::new().await;
    let faces = Faces::new(
        env.db.clone(),
        env.settings.clone(),
        None,
        env.pixels.clone(),
        FAKE_DETECTOR,
        FAKE_RECOGNIZER,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let faces = faces.with_detected_hook(Arc::new(move |_c, _m: MediaId, _now| {
        seen.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }));
    assert!(faces.engine().is_none());
    assert!(faces.status().await.unwrap().loaded.is_none());
    let m = env.photo(picture(&[(200, 200, RED)])).await;

    // Without an engine the job completes without work and the backfill waits.
    let job = gallery_faces::jobs::FacesJob::from_service(faces.clone());
    env.enqueue_scan(m).await;
    env.run(&job, &format!("media:{m}")).await.unwrap();
    assert!(env.faces_of(m).await.is_empty());
    let backfill = gallery_faces::jobs::BackfillJob::new(FAKE_DETECTOR, FAKE_RECOGNIZER)
        .with_slot(faces.engine_slot().clone());
    gallery_faces::jobs::schedule_backfill(&env.db, NOW)
        .await
        .unwrap();
    env.run(&backfill, "all").await.unwrap();
    let queued: i64 = env
        .query(|c| {
            c.query_row(
                "SELECT count(*) FROM jobs WHERE kind = 'faces' AND state = 'queued'",
                [],
                |r| r.get(0),
            )
        })
        .await;
    assert_eq!(queued, 0, "no work queued while no engine is loaded");

    // Wrong ids are refused; the configured ones are loaded and reported.
    assert!(
        faces
            .set_engine(Arc::new(FakeEngine::with_ids("x", "y")), NOW)
            .is_err()
    );
    faces.set_engine(Arc::new(FakeEngine::new()), NOW).unwrap();
    let st = faces.status().await.unwrap();
    assert!(st.engine_loaded);
    assert_eq!(st.loaded.unwrap().recognizer, FAKE_RECOGNIZER);
    faces.engine_loaded(NOW).await.unwrap();
    env.run(&backfill, "all").await.unwrap();
    env.run(&job, &format!("media:{m}")).await.unwrap();
    assert_eq!(env.faces_of(m).await.len(), 1);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the hook saw the detection"
    );

    // A manual box on the scanned photo is found by the backfill and embedded.
    faces
        .create_manual(
            m,
            gallery_types::FaceBox {
                x: 0.6,
                y: 0.6,
                w: 0.2,
                h: 0.2,
            },
            None,
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    env.db
        .write(move |tx| {
            tx.execute("UPDATE jobs SET state = 'done' WHERE kind = 'faces'", [])
                .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    gallery_faces::jobs::schedule_backfill(&env.db, NOW)
        .await
        .unwrap();
    env.run(&backfill, "all").await.unwrap();
    env.run(&job, &format!("media:{m}")).await.unwrap();
    let rows = env.faces_of(m).await;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.embeddings == 1), "{rows:?}");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the rescan re-detected (updated) the detector face"
    );
}

/// A photo with asset links of device 1: `local_id`, optional `cloud_id`.
async fn linked_photo(
    env: &Env,
    faces: &[(u32, u32, [u8; 3])],
    local: &str,
    cloud: Option<&str>,
) -> MediaId {
    let m = env.photo(picture(faces)).await;
    let (local, cloud) = (local.to_owned(), cloud.map(str::to_owned));
    env.db
        .write(move |tx| {
            tx.execute(
                "INSERT INTO asset_links (device_id, local_id, variant, cloud_id, media_id, created_at, updated_at)
                 VALUES (1, ?1, 'original', ?2, ?3, 1, 1)",
                rusqlite::params![local, cloud, m],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    m
}

fn export_json(persons: serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "format": apple::FORMAT,
        "schema": {"ZPERSON": ["ZPERSONUUID", "ZFULLNAME"]},
        "persons": persons,
    }))
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn apple_people_import_matches_snaps_inserts_and_is_idempotent() {
    let env = Env::new().await;
    device(&env, 1).await;
    // 800×600 photos. A face painted at (200, 200) side 120 has its centre at
    // (0.325, 0.433) from the top-left; Photos (assumed) counts y from the bottom.
    let scanned = linked_photo(&env, &[(200, 200, RED)], "L-1/L0/001", Some("G-1:001:abc")).await;
    env.scan(scanned).await;
    let unscanned = linked_photo(&env, &[(200, 200, GREEN)], "L-2/L0/001", None).await;
    let taken = linked_photo(&env, &[(200, 200, BLUE)], "L-3/L0/001", None).await;
    env.scan(taken).await;
    let bob = env.person("Bob").await;
    let blue_face = env.faces_of(taken).await[0].id;
    env.faces()
        .assign(blue_face, bob, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    let dup_a = env.person("Twin").await;
    let _dup_b = env.person("Twin").await;
    let face = |asset: &str, cloud: Option<&str>| {
        serde_json::json!({
            "asset_uuid": asset, "cloud_guid": cloud, "original_filename": "IMG_1.JPG",
            "center_x": 0.325, "center_y": 1.0 - 0.4333, "size": 0.15
        })
    };
    let doc = export_json(serde_json::json!([
        {"uuid": "P-1", "name": "Мария", "faces": [
            face("MAC-1", Some("G-1:002:mac")),
            face("L-2", None),
            face("L-3", None),
            face("NOPE", Some("G-404")),
        ]},
        {"uuid": "P-2", "name": "Twin", "faces": []},
        {"uuid": "P-3", "name": "", "faces": []},
    ]));
    let export = apple::parse(&doc).unwrap();

    // Dry run: a report, nothing written.
    let before: i64 = env
        .query(|c| c.query_row("SELECT count(*) FROM persons", [], |r| r.get(0)))
        .await;
    let dry = apple::import(
        &env.db,
        export.clone(),
        Options {
            dry_run: true,
            ..Options::default()
        },
        NOW,
    )
    .await
    .unwrap();
    let after: i64 = env
        .query(|c| c.query_row("SELECT count(*) FROM persons", [], |r| r.get(0)))
        .await;
    assert_eq!(before, after);
    let maria = &dry.persons[0];
    assert_eq!(maria.outcome, PersonOutcome::Created);
    assert_eq!((maria.snapped, maria.inserted), (1, 1));
    assert_eq!(maria.skipped.get(&Skip::OtherPerson), Some(&1));
    assert_eq!(dry.persons[1].outcome, PersonOutcome::AmbiguousName);
    assert_eq!(dry.persons[2].outcome, PersonOutcome::Invalid);
    assert_eq!(dry.matched_by.get(&MatchKey::CloudId), Some(&1));
    assert_eq!(dry.matched_by.get(&MatchKey::LocalId), Some(&2));
    assert_eq!(dry.unmatched.len(), 1);
    assert_eq!(dry.unmatched[0].asset_uuid, "NOPE");
    let _ = dup_a;

    // The real run.
    let r = apple::import(&env.db, export.clone(), Options::default(), NOW)
        .await
        .unwrap();
    let maria = r.persons[0].person_id.unwrap();
    assert_eq!(r.persons[0].outcome, PersonOutcome::Created);
    let snapped = &env.faces_of(scanned).await[0];
    assert_eq!(
        (
            snapped.state.as_str(),
            snapped.person,
            snapped.source.as_str()
        ),
        ("confirmed", Some(maria), "apple")
    );
    assert_eq!(snapped.embeddings, 1, "a snapped face keeps its embedding");
    let inserted = &env.faces_of(unscanned).await[0];
    assert_eq!(
        (
            inserted.state.as_str(),
            inserted.person,
            inserted.source.as_str()
        ),
        ("confirmed", Some(maria), "apple")
    );
    assert_eq!(inserted.embeddings, 0);
    // Bob's confirmed face stays his.
    assert_eq!(
        env.faces()
            .face(blue_face, gallery_types::Visibility::All)
            .await
            .unwrap()
            .person_id,
        Some(bob)
    );
    // The apple link names the person.
    let detail = env.faces().person(maria).await.unwrap();
    assert!(
        detail
            .links
            .iter()
            .any(|l| l.external_id == "P-1" && l.device_id.is_none())
    );
    // The scan embeds the inserted face through the normal pipeline (a seed).
    env.scan(unscanned).await;
    let rows = env.faces_of(unscanned).await;
    assert_eq!(
        rows.len(),
        1,
        "the detection is merged into the imported face: {rows:?}"
    );
    assert_eq!((rows[0].embeddings, rows[0].person), (1, Some(maria)));

    // Idempotent.
    let again = apple::import(&env.db, export, Options::default(), NOW)
        .await
        .unwrap();
    assert_eq!(again.persons[0].outcome, PersonOutcome::Linked);
    assert_eq!(again.persons[0].person_id, Some(maria));
    assert_eq!(
        (
            again.persons[0].snapped,
            again.persons[0].inserted,
            again.persons[0].unchanged
        ),
        (0, 0, 2)
    );

    // Unique file names match only when asked to.
    assert!(apple::parse(b"{\"format\": \"other\", \"persons\": []}").is_err());
}

#[test]
fn apple_face_boxes_follow_the_documented_convention() {
    let f = apple::ExportFace {
        asset_uuid: "A".into(),
        cloud_guid: None,
        original_filename: None,
        center_x: Some(0.5),
        center_y: Some(0.25),
        size: Some(0.2),
    };
    // Landscape 800×600: side = 0.2 × 800 px → w 0.2, h 0.2667; y from the bottom.
    let b = apple::face_box(&f, Some((800.0, 600.0)), false).unwrap();
    assert!(
        (b.w - 0.2).abs() < 1e-4 && (b.h - 0.2667).abs() < 1e-3,
        "{b:?}"
    );
    assert!((b.x - 0.4).abs() < 1e-4);
    assert!((b.y + b.h / 2.0 - 0.75).abs() < 1e-3);
    let top = apple::face_box(&f, Some((800.0, 600.0)), true).unwrap();
    assert!((top.y + top.h / 2.0 - 0.25).abs() < 1e-3);
    let none = apple::ExportFace {
        size: None,
        ..f.clone()
    };
    assert!(apple::face_box(&none, None, false).is_none());
    // A face crossing the edge keeps only its visible part: centre x 0.05, size 0.2
    // spans -0.05…0.15, clipped to 0…0.15 (not shifted to 0…0.2).
    let edge = apple::ExportFace {
        center_x: Some(0.05),
        center_y: Some(0.95),
        ..f.clone()
    };
    let b = apple::face_box(&edge, None, true).unwrap();
    assert!(b.x.abs() < 1e-6 && (b.w - 0.15).abs() < 1e-4, "{b:?}");
    assert!(
        (b.y - 0.85).abs() < 1e-4 && (b.h - 0.15).abs() < 1e-4,
        "{b:?}"
    );
    let bad = apple::ExportFace {
        center_x: Some(f64::NAN),
        ..f
    };
    assert!(apple::face_box(&bad, None, false).is_none());
}
