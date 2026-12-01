//! The `faces` job with the fake engine: detection, idempotent re-processing,
//! reconciliation with kept rows, Shotwell seeds, model changes, orientation edits,
//! undecodable files and the backfill.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;

use common::*;
use gallery_faces::engine::fake::FakeEngine;
use gallery_faces::geometry::reorient_box;
use gallery_faces::jobs::{BackfillJob, FacesJob};
use gallery_types::{FaceBox, MediaKind, Orientation};

#[tokio::test(flavor = "multi_thread")]
async fn detects_embeds_and_reprocessing_is_idempotent() {
    let env = Env::new().await;
    let m = env
        .photo(picture(&[(100, 100, RED), (500, 300, GREEN)]))
        .await;
    env.scan(m).await;
    let faces = env.faces_of(m).await;
    assert_eq!(faces.len(), 2);
    for f in &faces {
        assert_eq!(
            (f.state.as_str(), f.source.as_str(), f.embeddings),
            ("detected", "detector", 1)
        );
        assert!(f.landmarks);
    }
    // Box normalised to the 800×600 image.
    assert!((faces[0].bbox.x - 100.0 / 800.0).abs() < 1e-3);
    assert!((faces[0].bbox.w - 120.0 / 800.0).abs() < 1e-3);
    let scan: (String, String, i64) = env
        .query(move |c| {
            c.query_row(
                "SELECT detector, recognizer, faces FROM face_scans WHERE media_id = ?1",
                [m],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
        })
        .await;
    assert_eq!(scan, ("fake-detector".into(), "fake-recognizer".into(), 2));
    let before = changes(&env).await;
    // Up to date: nothing changes, ids stay.
    env.scan(m).await;
    assert_eq!(env.faces_of(m).await, faces);
    assert_eq!(changes(&env).await, before);
    // The index pass was scheduled by the scan.
    let queued: i64 = env
        .query(|c| {
            c.query_row(
                "SELECT count(*) FROM jobs WHERE kind = 'faces-index'",
                [],
                |r| r.get(0),
            )
        })
        .await;
    assert_eq!(queued, 1);
}

async fn changes(env: &Env) -> i64 {
    env.query(|c| c.query_row("SELECT count(*) FROM change_log", [], |r| r.get(0)))
        .await
}

#[tokio::test(flavor = "multi_thread")]
async fn rescan_keeps_user_decisions_and_drops_stale_detections() {
    let env = Env::new().await;
    let m = env
        .photo(picture(&[
            (100, 100, RED),
            (500, 300, GREEN),
            (300, 20, BLUE),
        ]))
        .await;
    env.scan(m).await;
    let f = env.faces_of(m).await;
    let at = |x: f32| f.iter().find(|r| (r.bbox.x - x).abs() < 0.01).unwrap().id;
    let (red, blue, green) = (at(100.0 / 800.0), at(300.0 / 800.0), at(500.0 / 800.0));
    let p = env.person("Ann").await;
    let faces = env.faces();
    faces
        .assign(red, p, gallery_types::Visibility::All, NOW)
        .await
        .unwrap(); // confirmed
    faces
        .reject(green, gallery_types::Visibility::All, NOW)
        .await
        .unwrap(); // "not a face"
    // The picture changes (new development): blue gone, a yellow face appears; the
    // detector model changes so the item is scanned again.
    env.pixels.images.lock().unwrap().insert(
        m,
        picture(&[(100, 100, RED), (500, 300, GREEN), (600, 20, YELLOW)]),
    );
    let env2 = Env {
        engine: Arc::new(FakeEngine::with_ids("fake-detector-2", "fake-recognizer")),
        ..env
    };
    env2.scan(m).await;
    let after = env2.faces_of(m).await;
    assert_eq!(after.len(), 3, "{after:?}");
    let get = |id| after.iter().find(|r| r.id == id);
    assert_eq!(get(red).map(|r| r.state.as_str()), Some("confirmed"));
    assert_eq!(
        get(green).map(|r| r.state.as_str()),
        Some("rejected"),
        "rejections are not resurrected"
    );
    assert!(get(blue).is_none(), "stale unreviewed detection deleted");
    let new: Vec<_> = after
        .iter()
        .filter(|r| r.id != red && r.id != green)
        .collect();
    assert_eq!(
        (new[0].state.as_str(), new[0].source.as_str()),
        ("detected", "detector")
    );
    assert!((new[0].bbox.x - 600.0 / 800.0).abs() < 0.01);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_undecodable_new_rendition_drops_stale_detections() {
    let env = Env::new().await;
    let m = env
        .photo(picture(&[(100, 100, RED), (500, 300, GREEN)]))
        .await;
    env.scan(m).await;
    let f = env.faces_of(m).await;
    assert_eq!(f.len(), 2);
    let p = env.person("Ann").await;
    env.faces()
        .assign(f[0].id, p, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    // A new rendition (another developer) that cannot be decoded.
    env.pixels.images.lock().unwrap().remove(&m);
    env.db
        .write(move |tx| {
            tx.execute("UPDATE media SET developer = 'shotwell' WHERE id = ?1", [m])
                .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    env.scan(m).await;
    let after = env.faces_of(m).await;
    assert_eq!(
        after.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![f[0].id],
        "the user's decision stays, the stale detection goes"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn shotwell_seeds_get_embeddings_without_duplicates() {
    let env = Env::new().await;
    let m = env
        .photo(picture(&[(100, 100, RED), (500, 300, GREEN)]))
        .await;
    let p = env.person("Seed").await;
    // A Shotwell box, looser than the detector's, around the red face; and one where
    // the detector finds nothing.
    env.db
        .write(move |tx| {
            tx.execute(
                "INSERT INTO faces (media_id, box_x, box_y, box_w, box_h, person_id, state, source, created_at, updated_at)
                 VALUES (?1, 0.11, 0.15, 0.17, 0.22, ?2, 'confirmed', 'shotwell', 0, 0),
                        (?1, 0.80, 0.02, 0.15, 0.20, ?2, 'confirmed', 'shotwell', 0, 0)",
                rusqlite::params![m, p],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    env.scan(m).await;
    let faces = env.faces_of(m).await;
    assert_eq!(faces.len(), 3, "{faces:?}");
    let shotwell: Vec<_> = faces.iter().filter(|f| f.source == "shotwell").collect();
    assert!(
        shotwell
            .iter()
            .all(|f| f.embeddings == 1 && f.person == Some(p))
    );
    // The matched seed got the detection's landmarks; the box-only seed has none.
    assert!(shotwell[0].landmarks && !shotwell[1].landmarks);
    // Only the green face is a new detection.
    let new: Vec<_> = faces.iter().filter(|f| f.source == "detector").collect();
    assert_eq!(new.len(), 1);
    assert!(new[0].bbox.x > 0.5);
}

#[tokio::test(flavor = "multi_thread")]
async fn orientation_edits_reproject_every_box() {
    let env = Env::new().await;
    let m = env.photo(picture(&[(100, 100, RED)])).await;
    env.scan(m).await;
    let before = env.faces_of(m).await[0].bbox;
    for (json, o) in [
        (r#"{"version":1,"orientation":6}"#, Orientation::RightTop),
        (r#"{"version":1,"orientation":2}"#, Orientation::TopRight),
        (r#"{"version":1}"#, Orientation::TopLeft),
    ] {
        let prev = env.faces_of(m).await[0].bbox;
        let prev_o: i64 = env
            .query(move |c| {
                c.query_row(
                    "SELECT coalesce(json_extract(edits_json, '$.orientation'), orientation) FROM media WHERE id = ?1",
                    [m],
                    |r| r.get(0),
                )
            })
            .await;
        let j = json.to_owned();
        env.db
            .write(move |tx| {
                tx.execute(
                    "UPDATE media SET edits_json = ?2, edits_rev = edits_rev + 1 WHERE id = ?1",
                    rusqlite::params![m, j],
                )
                .map_err(gallery_db::Error::from)
            })
            .await
            .unwrap();
        let now = env.faces_of(m).await[0].clone();
        let expected = reorient_box(&prev, Orientation::try_from(prev_o as u8).unwrap(), o);
        for (a, b) in [
            (now.bbox.x, expected.x),
            (now.bbox.y, expected.y),
            (now.bbox.w, expected.w),
            (now.bbox.h, expected.h),
        ] {
            assert!(
                (a - b).abs() < 1e-5,
                "{json}: {:?} vs {expected:?}",
                now.bbox
            );
        }
        assert!(!now.landmarks, "landmarks are dropped on re-projection");
        assert_eq!(now.embeddings, 1, "embeddings survive");
    }
    let back = env.faces_of(m).await[0].bbox;
    assert!((back.x - before.x).abs() < 1e-5 && (back.y - before.y).abs() < 1e-5);
}

#[tokio::test(flavor = "multi_thread")]
async fn trigger_matches_rust_geometry_for_all_orientation_pairs() {
    let env = Env::new().await;
    let m = env.photo(picture(&[])).await;
    let b = FaceBox {
        x: 0.1,
        y: 0.2,
        w: 0.3,
        h: 0.15,
    };
    for from in Orientation::ALL {
        for to in Orientation::ALL {
            let (f, t) = (u8::from(from), u8::from(to));
            env.db
                .write(move |tx| {
                    tx.execute("DELETE FROM faces", [])?;
                    tx.execute(
                        "UPDATE media SET orientation = ?2, edits_json = NULL WHERE id = ?1",
                        rusqlite::params![m, f],
                    )?;
                    tx.execute(
                        "INSERT INTO faces (media_id, box_x, box_y, box_w, box_h, state, source, created_at, updated_at)
                         VALUES (?1, 0.1, 0.2, 0.3, 0.15, 'manual', 'manual', 0, 0)",
                        [m],
                    )?;
                    tx.execute(
                        "UPDATE media SET edits_json = ?2 WHERE id = ?1",
                        rusqlite::params![m, format!(r#"{{"version":1,"orientation":{t}}}"#)],
                    )
                    .map_err(gallery_db::Error::from)
                })
                .await
                .unwrap();
            let got = env.faces_of(m).await[0].bbox;
            let want = reorient_box(&b, from, to);
            assert!(
                (got.x - want.x).abs() < 1e-5
                    && (got.y - want.y).abs() < 1e-5
                    && (got.w - want.w).abs() < 1e-5
                    && (got.h - want.h).abs() < 1e-5,
                "{from:?} → {to:?}: {got:?} vs {want:?}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn undecodable_photos_are_marked_and_not_backfilled_again() {
    let env = Env::new().await;
    let bad = env.media(MediaKind::Photo).await; // no pixels → Undecodable
    let good = env.photo(picture(&[(100, 100, RED)])).await;
    let video = env.media(MediaKind::Video).await;
    let trashed = env.photo(picture(&[(100, 100, RED)])).await;
    env.db
        .write(move |tx| {
            tx.execute("UPDATE media SET trashed_at = 1 WHERE id = ?1", [trashed])
                .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    env.scan(bad).await;
    let err: Option<String> = env
        .query(move |c| {
            c.query_row(
                "SELECT error FROM face_scans WHERE media_id = ?1",
                [bad],
                |r| r.get(0),
            )
        })
        .await;
    assert!(err.is_some());
    // Backfill enqueues only the unscanned live photo.
    gallery_faces::jobs::schedule_backfill(&env.db, NOW)
        .await
        .unwrap();
    let h = BackfillJob::new("fake-detector", "fake-recognizer");
    env.run(&h, "all").await.unwrap();
    let keys: Vec<String> = env
        .query(|c| {
            c.prepare(
                "SELECT key FROM jobs WHERE kind = 'faces' AND state = 'queued' ORDER BY key",
            )?
            .query_map([], |r| r.get(0))?
            .collect()
        })
        .await;
    assert_eq!(
        keys,
        vec![format!("media:{good}")],
        "video {video}, trashed {trashed}"
    );
    // Processing it, then backfilling again, enqueues nothing.
    let p = FacesJob::new(env.pipeline());
    env.run(&p, &format!("media:{good}")).await.unwrap();
    gallery_faces::jobs::schedule_backfill(&env.db, NOW)
        .await
        .unwrap();
    env.run(&h, "all").await.unwrap();
    let queued: i64 = env
        .query(|c| {
            c.query_row(
                "SELECT count(*) FROM jobs WHERE kind = 'faces' AND state = 'queued'",
                [],
                |r| r.get(0),
            )
        })
        .await;
    assert_eq!(queued, 0);
    let st = env.faces().status().await.unwrap();
    assert_eq!(
        (st.photos, st.scanned, st.unreadable, st.faces),
        (2, 2, 1, 1)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_boxes_are_embedded_by_the_next_scan() {
    let env = Env::new().await;
    let m = env.photo(picture(&[(100, 100, RED)])).await;
    env.scan(m).await;
    let p = env.person("Bob").await;
    let b = FaceBox {
        x: 0.6,
        y: 0.5,
        w: 0.1,
        h: 0.15,
    };
    let f = env
        .faces()
        .create_manual(m, b, Some(p), gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    assert_eq!(f.state, gallery_types::FaceState::Manual);
    let (prio, state): (i32, String) = env
        .query(move |c| {
            c.query_row(
                "SELECT priority, state FROM jobs WHERE kind = 'faces' AND key = ?1",
                [format!("media:{m}")],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .await;
    assert_eq!(
        (prio, state.as_str()),
        (gallery_db::jobs::priority::INTERACTIVE, "queued")
    );
    let p2 = FacesJob::new(env.pipeline());
    env.run(&p2, &format!("media:{m}")).await.unwrap();
    let manual = env
        .faces_of(m)
        .await
        .into_iter()
        .find(|r| r.id == f.id)
        .unwrap();
    assert_eq!(manual.embeddings, 1);
    assert_eq!(manual.person, Some(p));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_orientation_change_during_the_scan_is_retried() {
    use gallery_faces::pipeline::{Plan, analyze, apply, plan};
    let env = Env::new().await;
    let m = env.photo(picture(&[(100, 100, RED)])).await;
    let Plan::Analyze {
        needs,
        rendition,
        orientation,
    } = env
        .db
        .read(move |tx| plan(tx, m, "fake-detector", "fake-recognizer"))
        .await
        .unwrap()
    else {
        panic!("needs a scan")
    };
    let img = env.pixels.images.lock().unwrap().get(&m).cloned().unwrap();
    let a = analyze(env.engine.as_ref(), &img, &needs, &env.settings).unwrap();
    // The user rotates the photo while the detector runs.
    env.db
        .write(move |tx| {
            tx.execute(
                r#"UPDATE media SET edits_json = '{"version":1,"orientation":6}' WHERE id = ?1"#,
                [m],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    let r = env
        .db
        .write(move |tx| {
            apply(
                tx,
                m,
                &a,
                "fake-detector",
                "fake-recognizer",
                &rendition,
                orientation,
                NOW,
            )
        })
        .await;
    assert!(matches!(r, Err(gallery_faces::Error::Conflict(_))), "{r:?}");
    assert!(env.faces_of(m).await.is_empty(), "nothing written");
    // The retry scans the new frame.
    env.scan(m).await;
    let f = env.faces_of(m).await;
    assert_eq!(f.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_seed_embedded_later_reaches_faces_indexed_earlier() {
    let env = Env::new().await;
    // An unknown red face is scanned and indexed first.
    let early = env.photo(picture(&[(100, 100, RED)])).await;
    env.scan(early).await;
    env.index().await;
    let unknown = env.faces_of(early).await[0].id;
    // Then a Shotwell seed of the same person, without an embedding, is imported.
    let p = env.person("Seed").await;
    env.index().await; // consumes the dirty mark of the (still unembedded) person
    let late = env.photo(picture(&[(300, 200, [235, 25, 25])])).await;
    env.db
        .write(move |tx| {
            tx.execute(
                "INSERT INTO faces (media_id, box_x, box_y, box_w, box_h, person_id, state, source, created_at, updated_at)
                 VALUES (?1, 0.37, 0.33, 0.16, 0.21, ?2, 'confirmed', 'shotwell', 0, 0)",
                rusqlite::params![late, p],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    env.scan(late).await;
    env.index().await;
    let f = env
        .faces()
        .face(unknown, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!(
        (f.state, f.person_id),
        (gallery_types::FaceState::Suggested, Some(p))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_rendition_makes_the_scan_stale() {
    use gallery_faces::pipeline::{Plan, plan};
    let env = Env::new().await;
    let m = env.photo(picture(&[(100, 100, RED)])).await;
    env.scan(m).await;
    let fresh = env
        .db
        .read(move |tx| plan(tx, m, "fake-detector", "fake-recognizer"))
        .await
        .unwrap();
    assert_eq!(fresh, Plan::Skip("up to date"));
    env.db
        .write(move |tx| {
            tx.execute("UPDATE media SET developer = 'camera' WHERE id = ?1", [m])
                .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    let stale = env
        .db
        .read(move |tx| plan(tx, m, "fake-detector", "fake-recognizer"))
        .await
        .unwrap();
    assert!(
        matches!(stale, Plan::Analyze { ref rendition, .. } if rendition == "0:camera"),
        "{stale:?}"
    );
    // The backfill sweep picks it up.
    let n = env
        .db
        .write(move |tx| {
            gallery_faces::jobs::backfill_step(tx, 0, "fake-detector", "fake-recognizer", NOW)
        })
        .await
        .unwrap();
    assert_eq!(n, Some(m.0));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sweep_leaves_recently_failed_photos_alone() {
    let env = Env::new().await;
    let m = env.photo(picture(&[(100, 100, RED)])).await;
    env.enqueue_scan(m).await;
    let key = format!("media:{m}");
    env.db
        .write(move |tx| {
            tx.execute(
                "UPDATE jobs SET state = 'failed', updated_at = ?2 WHERE kind = 'faces' AND key = ?1",
                rusqlite::params![key, NOW],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    let step = |now| {
        env.db.write(move |tx| {
            gallery_faces::jobs::backfill_step(tx, 0, "fake-detector", "fake-recognizer", now)
        })
    };
    assert_eq!(step(NOW).await.unwrap(), None);
    let later = NOW.saturating_add(
        gallery_faces::jobs::FAILED_RETRY_AFTER + std::time::Duration::from_secs(1),
    );
    assert_eq!(step(later).await.unwrap(), Some(m.0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_rendition_replaces_kept_embeddings_and_reindexes() {
    let env = Env::new().await;
    let m = env
        .photo(picture(&[(100, 100, RED), (500, 300, GREEN)]))
        .await;
    env.scan(m).await;
    env.index().await;
    let f = env.faces_of(m).await;
    let p = env.person("Ann").await;
    env.faces()
        .assign(f[0].id, p, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    env.index().await;
    let vec_of = |id: gallery_types::FaceId| {
        env.query(move |c| {
            c.query_row(
                "SELECT vec FROM face_embeddings WHERE face_id = ?1",
                [id],
                |r| r.get::<_, Vec<u8>>(0),
            )
        })
    };
    let (red0, green0) = (vec_of(f[0].id).await, vec_of(f[1].id).await);
    // A new development shows other colours at the same places.
    env.pixels
        .images
        .lock()
        .unwrap()
        .insert(m, picture(&[(100, 100, BLUE), (500, 300, YELLOW)]));
    env.db
        .write(move |tx| {
            tx.execute("UPDATE media SET developer = 'camera' WHERE id = ?1", [m])
                .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    env.scan(m).await;
    let after = env.faces_of(m).await;
    assert_eq!(
        after.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![f[0].id, f[1].id]
    );
    assert_ne!(
        vec_of(f[0].id).await,
        red0,
        "kept (confirmed) face re-embedded"
    );
    assert_ne!(vec_of(f[1].id).await, green0, "unreviewed face re-embedded");
    let unindexed: i64 = env
        .query(move |c| {
            c.query_row(
                "SELECT count(*) FROM faces WHERE media_id = ?1 AND indexed = 0",
                [m],
                |r| r.get(0),
            )
        })
        .await;
    assert!(unindexed >= 2, "{unindexed}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_face_confirmed_during_a_rescan_forces_another_scan() {
    use gallery_faces::pipeline::{Plan, analyze, apply, plan};
    let env = Env::new().await;
    let m = env.photo(picture(&[(100, 100, RED)])).await;
    env.scan(m).await;
    let face = env.faces_of(m).await[0].id;
    env.db
        .write(move |tx| {
            tx.execute("UPDATE media SET developer = 'camera' WHERE id = ?1", [m])
                .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    let Plan::Analyze {
        needs,
        rendition,
        orientation,
    } = env
        .db
        .read(move |tx| plan(tx, m, "fake-detector", "fake-recognizer"))
        .await
        .unwrap()
    else {
        panic!("rendition changed")
    };
    assert!(needs.is_empty(), "the face is unreviewed at planning time");
    let img = env.pixels.images.lock().unwrap().get(&m).cloned().unwrap();
    let a = analyze(env.engine.as_ref(), &img, &needs, &env.settings).unwrap();
    let p = env.person("Ann").await;
    env.faces()
        .assign(face, p, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    let r = env
        .db
        .write(move |tx| {
            apply(
                tx,
                m,
                &a,
                "fake-detector",
                "fake-recognizer",
                &rendition,
                orientation,
                NOW,
            )
        })
        .await;
    assert!(matches!(r, Err(gallery_faces::Error::Conflict(_))), "{r:?}");
}
