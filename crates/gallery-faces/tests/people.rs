//! Recognition, rejection memory, auto-confirmation, clustering and the people
//! operations (create from cluster, merge, split, delete, links) on a real database
//! with the fake engine.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;

use common::*;
use gallery_faces::engine::fake::FakeEngine;
use gallery_faces::{Error, FacesSettings, Thresholds};
use gallery_types::api::people::{
    CreatePersonRequest, MergePeopleRequest, PersonLink, PersonLinkSource, UpdatePersonRequest,
};
use gallery_types::{FaceClusterId, FaceId, FaceState};

async fn one_face(env: &Env, colour: [u8; 3]) -> FaceId {
    let m = env.photo(picture(&[(200, 200, colour)])).await;
    env.scan(m).await;
    env.faces_of(m).await[0].id
}

#[tokio::test(flavor = "multi_thread")]
async fn suggestions_follow_seeds_and_rejections_are_remembered() {
    let env = Env::new().await;
    let seed = one_face(&env, RED).await;
    let p = env.person("Ann").await;
    env.faces()
        .assign(seed, p, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    let similar = one_face(&env, [230, 30, 25]).await;
    let other = one_face(&env, GREEN).await;
    env.index().await;
    let f = env
        .faces()
        .face(similar, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Suggested, Some(p)));
    assert!(f.score.unwrap() > 0.9);
    assert_eq!(
        env.faces()
            .face(other, gallery_types::Visibility::All)
            .await
            .unwrap()
            .state,
        FaceState::Detected
    );
    let page = env.faces().suggestions(Some(p), 10, None).await.unwrap();
    assert_eq!(
        page.items.iter().map(|f| f.id).collect::<Vec<_>>(),
        vec![similar]
    );
    assert_eq!(
        env.faces()
            .person(p)
            .await
            .unwrap()
            .summary
            .suggestion_count,
        1
    );

    // Reject: remembered; later passes never propose Ann again, even after her seeds
    // change.
    let r = env
        .faces()
        .reject(similar, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    assert_eq!((r.state, r.person_id), (FaceState::Detected, None));
    let more = one_face(&env, [235, 25, 20]).await;
    env.faces()
        .assign(more, p, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    env.index().await;
    let f = env
        .faces()
        .face(similar, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Detected, None));
    // Confirming explicitly overrides the rejection.
    let c = env
        .faces()
        .confirm(similar, Some(p), gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    assert_eq!((c.state, c.person_id), (FaceState::Confirmed, Some(p)));
    let rejections: i64 = env
        .query(move |c| {
            c.query_row(
                "SELECT count(*) FROM face_rejections WHERE face_id = ?1",
                [similar],
                |r| r.get(0),
            )
        })
        .await;
    assert_eq!(rejections, 0);
    // Confirming without a person needs a suggestion.
    assert!(matches!(
        env.faces()
            .confirm(other, None, gallery_types::Visibility::All, NOW)
            .await,
        Err(Error::Invalid { .. })
    ));
    // Rejecting an unassigned detection dismisses it.
    assert_eq!(
        env.faces()
            .reject(other, gallery_types::Visibility::All, NOW)
            .await
            .unwrap()
            .state,
        FaceState::Rejected
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn thresholds_and_auto_confirmation() {
    let settings = FacesSettings {
        thresholds: Thresholds {
            match_threshold: 0.9,
            auto_confirm_threshold: Some(0.995),
            cluster_threshold: 0.9,
        },
        ..FacesSettings::default()
    };
    let env = Env::with(settings, Arc::new(FakeEngine::new())).await;
    let seed = one_face(&env, RED).await;
    let p = env.person("Ann").await;
    env.faces()
        .assign(seed, p, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    let same = one_face(&env, RED).await; // identical colour: similarity ≈ 1
    let near = one_face(&env, [200, 60, 60]).await; // between the thresholds
    let far = one_face(&env, [160, 160, 40]).await; // below the match threshold
    env.index().await;
    let s = env
        .faces()
        .face(same, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((s.state, s.person_id), (FaceState::Confirmed, Some(p)));
    let auto: bool = env
        .query(move |c| {
            c.query_row(
                "SELECT auto_confirmed FROM faces WHERE id = ?1",
                [same],
                |r| r.get(0),
            )
        })
        .await;
    assert!(auto);
    let n = env
        .faces()
        .face(near, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!(n.state, FaceState::Suggested, "{n:?}");
    assert_eq!(
        env.faces()
            .face(far, gallery_types::Visibility::All)
            .await
            .unwrap()
            .state,
        FaceState::Detected
    );
    // Auto-confirmed faces are not seeds: a face matching only the auto-confirmed one
    // (and not the human-confirmed seed) is not suggested through it.
    let seeds: i64 = env
        .query(|c| {
            c.query_row(
                "SELECT count(*) FROM faces WHERE state = 'confirmed' AND auto_confirmed = 0",
                [],
                |r| r.get(0),
            )
        })
        .await;
    assert_eq!(seeds, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn clusters_are_stable_and_become_people() {
    let env = Env::new().await;
    let mut blues = Vec::new();
    for _ in 0..4 {
        blues.push(one_face(&env, BLUE).await);
    }
    let lone = one_face(&env, YELLOW).await;
    env.index().await;
    let page = env.faces().clusters(10, None).await.unwrap();
    assert_eq!(page.items.len(), 1, "{page:?}");
    let c = &page.items[0];
    assert_eq!(c.size, 4);
    assert!(c.id.0 >= 1);
    assert_eq!(
        env.faces()
            .face(lone, gallery_types::Visibility::All)
            .await
            .unwrap()
            .state,
        FaceState::Detected
    );
    // A new member joins the same label.
    let fifth = one_face(&env, BLUE).await;
    env.index().await;
    let page = env.faces().clusters(10, None).await.unwrap();
    assert_eq!((page.items[0].id, page.items[0].size), (c.id, 5));
    let label: Option<i64> = env
        .query(move |c| {
            c.query_row("SELECT cluster_id FROM faces WHERE id = ?1", [fifth], |r| {
                r.get(0)
            })
        })
        .await;
    assert_eq!(label, Some(c.id.0));
    // Name the cluster.
    let person = env
        .faces()
        .create_person(
            CreatePersonRequest {
                name: "  Blue  ".into(),
                cluster_id: Some(c.id),
                faces: vec![],
            },
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(person.summary.name, "Blue");
    assert_eq!(person.summary.face_count, 5);
    assert!(person.summary.cover_face_id.is_some());
    assert!(
        env.faces()
            .clusters(10, None)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    // An unknown cluster is a 404.
    let r = env
        .faces()
        .create_person(
            CreatePersonRequest {
                name: "X".into(),
                cluster_id: Some(FaceClusterId(999)),
                faces: vec![],
            },
            gallery_types::Visibility::All,
            NOW,
        )
        .await;
    assert!(matches!(r, Err(Error::NotFound("cluster"))));
}

#[tokio::test(flavor = "multi_thread")]
async fn naming_a_cluster_leaves_trashed_faces_alone() {
    let env = Env::new().await;
    let mut blues = Vec::new();
    for _ in 0..4 {
        blues.push(one_face(&env, BLUE).await);
    }
    env.index().await;
    let page = env.faces().clusters(10, None).await.unwrap();
    let cluster = page.items[0].id;
    let trashed = blues[0];
    env.db
        .write(move |c| {
            c.execute(
                "UPDATE media SET trashed_at = 1 WHERE id = (SELECT media_id FROM faces WHERE id = ?1)",
                [trashed],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    let person = env
        .faces()
        .create_person(
            CreatePersonRequest {
                name: "Blue".into(),
                cluster_id: Some(cluster),
                faces: vec![],
            },
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(person.summary.face_count, 3);
    let f = env
        .faces()
        .face(trashed, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Detected, None));
}

#[tokio::test(flavor = "multi_thread")]
async fn single_face_decisions_log_the_destination_person() {
    let env = Env::new().await;
    let face = one_face(&env, RED).await;
    let p = env.person("Ann").await;
    async fn logged(env: &Env, p: gallery_types::PersonId) -> i64 {
        env.query(move |c| {
            c.query_row(
                "SELECT count(*) FROM change_log WHERE entity = 'person' AND entity_id = ?1",
                [p.0],
                |r| r.get::<_, i64>(0),
            )
        })
        .await
    }
    let before = logged(&env, p).await;
    env.faces()
        .assign(face, p, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    assert_eq!(logged(&env, p).await, before + 1, "assign");
    let q = env.person("Bob").await;
    let before = logged(&env, q).await;
    env.faces()
        .confirm(face, Some(q), gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    assert_eq!(
        logged(&env, q).await,
        before + 1,
        "confirm as another person"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_index_pass_clears_only_the_dirty_marks_it_read() {
    let env = Env::new().await;
    let a = env.person("A").await;
    let b = env.person("B").await;
    env.exec("DELETE FROM face_index_dirty").await;
    let gen_of = |p: gallery_types::PersonId| {
        env.query(move |c| {
            use gallery_db::rusqlite::OptionalExtension;
            c.query_row(
                "SELECT gen FROM face_index_dirty WHERE person_id = ?1",
                [p.0],
                |r| r.get::<_, i64>(0),
            )
            .optional()
        })
    };
    env.db
        .write(move |c| gallery_faces::ops::mark_dirty(c, a))
        .await
        .unwrap();
    // A pass reads A's mark ...
    let marks = env
        .db
        .read(|c| gallery_faces::index::load(c, gallery_faces::engine::fake::FAKE_RECOGNIZER))
        .await
        .unwrap()
        .dirty_marks;
    assert_eq!(marks, vec![(a, 1)]);
    // ... meanwhile A is deleted (its mark goes) and B is marked: generation 1 again.
    env.db
        .write(move |c| {
            c.execute("DELETE FROM persons WHERE id = ?1", [a.0])
                .map_err(gallery_db::Error::from)?;
            gallery_faces::ops::mark_dirty(c, b)
        })
        .await
        .unwrap();
    assert_eq!(gen_of(b).await, Some(1));
    env.db
        .write(move |c| {
            gallery_faces::index::clear_dirty(c, &marks).map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(
        gen_of(b).await,
        Some(1),
        "B's mark was never read by the pass"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn purging_a_seed_withdraws_the_suggestions_it_made() {
    let env = Env::new().await;
    let seed = one_face(&env, RED).await;
    let p = env.person("Ann").await;
    env.faces()
        .assign(seed, p, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    let similar = one_face(&env, [230, 30, 25]).await;
    env.index().await;
    let f = env
        .faces()
        .face(similar, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Suggested, Some(p)));
    let dirty = || {
        env.query(|c| {
            c.query_row("SELECT count(*) FROM face_index_dirty", [], |r| {
                r.get::<_, i64>(0)
            })
        })
    };
    assert_eq!(dirty().await, 0);
    // The seed's photo is deleted (purge, removal): its face goes with the row, and the
    // schema marks Ann dirty.
    env.db
        .write(move |c| {
            c.execute(
                "DELETE FROM media WHERE id = (SELECT media_id FROM faces WHERE id = ?1)",
                [seed],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(dirty().await, 1);
    // The library's delete hook schedules the pass, which withdraws the suggestion.
    let scheduled = env
        .db
        .write(|c| gallery_faces::ops::schedule_index_if_dirty(c, NOW))
        .await
        .unwrap();
    assert!(scheduled);
    let queued: i64 = env
        .query(|c| {
            c.query_row(
                "SELECT count(*) FROM jobs WHERE kind = 'faces-index' AND state = 'queued'",
                [],
                |r| r.get(0),
            )
        })
        .await;
    assert_eq!(queued, 1);
    env.index().await;
    let f = env
        .faces()
        .face(similar, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Detected, None));
    assert_eq!(dirty().await, 0);
    // Nothing dirty: deleting media without seed faces schedules nothing.
    let none = env
        .db
        .write(|c| gallery_faces::ops::schedule_index_if_dirty(c, NOW))
        .await
        .unwrap();
    assert!(!none);
}

#[tokio::test(flavor = "multi_thread")]
async fn restored_faces_are_re_evaluated() {
    let env = Env::new().await;
    let seed = one_face(&env, RED).await;
    let p = env.person("Ann").await;
    env.faces()
        .assign(seed, p, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    let similar = one_face(&env, [230, 30, 25]).await;
    env.index().await;
    let f = env
        .faces()
        .face(similar, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Suggested, Some(p)));
    let set_trashed = |trashed: Option<i64>| {
        env.db.write(move |c| {
            c.execute(
                "UPDATE media SET trashed_at = ?2 WHERE id = (SELECT media_id FROM faces WHERE id = ?1)",
                gallery_db::rusqlite::params![similar, trashed],
            )
            .map_err(gallery_db::Error::from)
        })
    };
    // While its photo is in the trash, Ann's only seed goes: the pass skips the face.
    set_trashed(Some(1)).await.unwrap();
    env.faces()
        .reject(seed, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    env.index().await;
    let f = env
        .faces()
        .face(similar, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Suggested, Some(p)));
    // Restored: the next pass withdraws the stale suggestion.
    set_trashed(None).await.unwrap();
    env.index().await;
    let f = env
        .faces()
        .face(similar, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Detected, None));
}

#[tokio::test(flavor = "multi_thread")]
async fn merge_split_delete_and_links_bookkeeping() {
    let env = Env::new().await;
    let a_face = one_face(&env, RED).await;
    let b_face = one_face(&env, GREEN).await;
    let b_face2 = one_face(&env, GREEN).await;
    let a = env.person("Ann").await;
    let b = env.person("Bea").await;
    let f = env.faces();
    f.assign(a_face, a, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    f.assign(b_face, b, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    f.assign(b_face2, b, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    // A rejection of Bea for the red face, and links on both.
    f.reject(
        f.confirm(a_face, Some(b), gallery_types::Visibility::All, NOW)
            .await
            .unwrap()
            .id,
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    f.assign(a_face, a, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    let link = |id: &str| PersonLink {
        source: PersonLinkSource::Apple,
        external_id: id.into(),
        device_id: None,
        label: Some("x".into()),
    };
    f.add_link(a, link("A-UUID"), NOW).await.unwrap();
    f.add_link(b, link("B-UUID"), NOW).await.unwrap();
    // Idempotent for the same person, conflict for another.
    assert_eq!(
        f.add_link(a, link("A-UUID"), NOW)
            .await
            .unwrap()
            .links
            .len(),
        1
    );
    assert!(matches!(
        f.add_link(b, link("A-UUID"), NOW).await,
        Err(Error::Conflict(_))
    ));
    // Contact links need a device.
    let contact = PersonLink {
        source: PersonLinkSource::Contact,
        ..link("c1")
    };
    assert!(matches!(
        f.add_link(a, contact, NOW).await,
        Err(Error::Invalid { .. })
    ));
    // Apple links are library-wide: no device.
    let scoped = PersonLink {
        device_id: Some(gallery_types::DeviceId(1)),
        ..link("D-UUID")
    };
    assert!(matches!(
        f.add_link(a, scoped, NOW).await,
        Err(Error::Invalid { .. })
    ));
    let raw: Result<usize, gallery_db::Error> = env
        .db
        .write(move |c| {
            c.execute_batch(
                "INSERT INTO users (id, username, username_key, display_name, role, webauthn_user_id, created_at, updated_at) \
                 VALUES (77, 'u77', 'u77', 'U', 'admin', zeroblob(16), 1, 1); \
                 INSERT INTO devices (id, user_id, name, platform, public_key_jwk, jkt, scopes_json, created_at) \
                 VALUES (77, 77, 'd', 'ios', '{}', 'jkt-77', '[]', 1);",
            )?;
            c.execute(
                "INSERT INTO person_links (person_id, source, external_id, device_id, created_at) \
                 VALUES (?1, 'apple', 'E-UUID', NULL, 1)",
                [a.0],
            )?;
            c.execute(
                "UPDATE person_links SET device_id = 77 WHERE external_id = 'E-UUID'",
                [],
            )
            .map_err(gallery_db::Error::from)
        })
        .await;
    let err = raw.unwrap_err().to_string();
    assert!(err.contains("apple links have no device"), "{err}");

    // A face the user rejected for Ann that recognition later auto-confirmed for Bea:
    // merging Bea into Ann must not turn it into a confirmed face of Ann.
    let auto_face = one_face(&env, GREEN).await;
    f.reject(
        f.confirm(auto_face, Some(a), gallery_types::Visibility::All, NOW)
            .await
            .unwrap()
            .id,
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    env.db
        .write(move |c| {
            c.execute(
                "UPDATE faces SET state = 'confirmed', person_id = ?2, score = 0.9, auto_confirmed = 1, indexed = 1 \
                 WHERE id = ?1",
                [auto_face.0, b.0],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();

    // And the mirror case: a face auto-confirmed for Ann (and chosen as her cover) that
    // the user rejected for Bea. The rejection moves to Ann with the merge, so the face
    // leaves her, her cover is cleared and the change is logged.
    let own_face = one_face(&env, RED).await;
    f.reject(
        f.confirm(own_face, Some(b), gallery_types::Visibility::All, NOW)
            .await
            .unwrap()
            .id,
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    env.db
        .write(move |c| {
            c.execute(
                "UPDATE faces SET state = 'confirmed', person_id = ?2, score = 0.9, auto_confirmed = 1, indexed = 1 \
                 WHERE id = ?1",
                [own_face.0, a.0],
            )?;
            c.execute(
                "UPDATE persons SET cover_face_id = ?1 WHERE id = ?2",
                [own_face.0, a.0],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    let before_merge: i64 = env
        .query(|c| {
            c.query_row("SELECT coalesce(max(seq), 0) FROM change_log", [], |r| {
                r.get(0)
            })
        })
        .await;

    // Merge Bea into Ann: faces, links and rejections move; Bea disappears.
    let merged = f
        .merge_people(
            MergePeopleRequest {
                people: vec![b],
                into: a,
            },
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(merged.summary.face_count, 3);
    assert_eq!(merged.links.len(), 2);
    assert!(matches!(f.person(b).await, Err(Error::NotFound("person"))));
    let rej: Vec<(i64, i64)> = env
        .query(|c| {
            c.prepare("SELECT face_id, person_id FROM face_rejections")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        })
        .await;
    assert!(
        rej.iter().all(|(face, _)| *face != a_face.0),
        "the confirmed face's contradicting rejection is gone: {rej:?}"
    );
    assert!(
        rej.contains(&(auto_face.0, a.0)),
        "the rejection of an auto-confirmed face survives the merge: {rej:?}"
    );
    // Unassigned and due for matching again (`indexed = 0`), like a rejected face.
    let auto: (String, Option<i64>, i64, i64) = env
        .query(move |c| {
            c.query_row(
                "SELECT state, person_id, auto_confirmed, indexed FROM faces WHERE id = ?1",
                [auto_face.0],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
        })
        .await;
    assert_eq!(auto, ("detected".to_owned(), None, 0, 0));
    let (own_state, cover, logged): (String, Option<i64>, i64) = env
        .query(move |c| {
            c.query_row(
                "SELECT (SELECT state || ':' || indexed FROM faces WHERE id = ?1),
                        (SELECT cover_face_id FROM persons WHERE id = ?2),
                        (SELECT count(*) FROM change_log
                          WHERE seq > ?3 AND entity = 'face' AND entity_id = ?1)",
                [own_face.0, a.0, before_merge],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
        })
        .await;
    assert_eq!(own_state, "detected:0");
    assert_eq!(cover, None, "a dropped face is no longer the cover");
    assert_eq!(logged, 1, "the dropped face is in the change log");
    assert!(matches!(
        f.merge_people(
            MergePeopleRequest {
                people: vec![a],
                into: a
            },
            NOW
        )
        .await,
        Err(Error::Invalid { .. })
    ));

    // Split: a new person from one of Ann's faces records "not Ann" for it.
    let split = f
        .create_person(
            CreatePersonRequest {
                name: "Bea again".into(),
                cluster_id: None,
                faces: vec![b_face2],
            },
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(split.summary.face_count, 1);
    assert_eq!(f.person(a).await.unwrap().summary.face_count, 2);
    let not_ann: i64 = env
        .query(move |c| {
            c.query_row(
                "SELECT count(*) FROM face_rejections WHERE face_id = ?1 AND person_id = ?2",
                rusqlite::params![b_face2, a],
                |r| r.get(0),
            )
        })
        .await;
    assert_eq!(not_ann, 1);

    // Rename / hide / cover.
    let u = f
        .update_person(
            a,
            UpdatePersonRequest {
                name: Some("Anna".into()),
                hidden: Some(true),
                cover_face_id: Some(Some(a_face)),
            },
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(
        (
            u.summary.name.as_str(),
            u.summary.hidden,
            u.summary.cover_face_id
        ),
        ("Anna", true, Some(a_face))
    );
    let bad_cover = UpdatePersonRequest {
        cover_face_id: Some(Some(b_face2)),
        ..UpdatePersonRequest::default()
    };
    assert!(matches!(
        f.update_person(a, bad_cover, gallery_types::Visibility::All, NOW)
            .await,
        Err(Error::Invalid { .. })
    ));
    let empty = UpdatePersonRequest {
        name: Some(" ".into()),
        ..UpdatePersonRequest::default()
    };
    assert!(matches!(
        f.update_person(a, empty, gallery_types::Visibility::All, NOW)
            .await,
        Err(Error::Invalid { .. })
    ));
    // Hidden people are listed only on request.
    let q = gallery_types::api::people::PeopleQuery::default();
    let names: Vec<String> = f
        .list_people(q.clone(), 10)
        .await
        .unwrap()
        .items
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, vec!["Bea again".to_owned()]);
    let all = f
        .list_people(
            gallery_types::api::people::PeopleQuery {
                hidden: Some(true),
                q: Some("ANN".into()),
                ..q
            },
            10,
        )
        .await
        .unwrap();
    assert_eq!(all.items.len(), 1);

    // Remove a link; delete the person: faces become unassigned detections.
    let d = f
        .remove_link(a, PersonLinkSource::Apple, "B-UUID".into(), None, NOW)
        .await
        .unwrap();
    assert_eq!(d.links.len(), 1);
    assert!(matches!(
        f.remove_link(a, PersonLinkSource::Apple, "nope".into(), None, NOW)
            .await,
        Err(Error::NotFound("link"))
    ));
    f.delete_person(a, NOW).await.unwrap();
    let fa = f
        .face(a_face, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((fa.state, fa.person_id), (FaceState::Detected, None));
    let links: i64 = env
        .query(|c| c.query_row("SELECT count(*) FROM person_links", [], |r| r.get(0)))
        .await;
    assert_eq!(links, 0);
    // Every mutation is in the change log.
    let persons_logged: i64 = env
        .query(|c| {
            c.query_row(
                "SELECT count(DISTINCT entity_id) FROM change_log WHERE entity = 'person'",
                [],
                |r| r.get(0),
            )
        })
        .await;
    assert!(persons_logged >= 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn covers_follow_faces_and_suggestion_pages_are_exact() {
    let env = Env::new().await;
    let f1 = one_face(&env, RED).await;
    let a = env.person("A").await;
    let b = env.person("B").await;
    let faces = env.faces();
    faces
        .assign(f1, a, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    faces
        .update_person(
            a,
            UpdatePersonRequest {
                cover_face_id: Some(Some(f1)),
                ..UpdatePersonRequest::default()
            },
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    faces
        .assign(f1, b, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    assert_eq!(faces.person(a).await.unwrap().summary.cover_face_id, None);
    assert_eq!(
        faces.person(b).await.unwrap().summary.cover_face_id,
        Some(f1)
    );

    // Suggestions with awkward float scores page without duplicates or gaps.
    let m = env.photo(picture(&[])).await;
    let mut ids = Vec::new();
    for s in [0.7f32, 0.1 + 0.2, 0.3, 0.7, 1.0 / 3.0] {
        let id: i64 = env
            .db
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO faces (media_id, box_x, box_y, box_w, box_h, person_id, state, source, score, created_at, updated_at)
                     VALUES (?1, 0.1, 0.1, 0.1, 0.1, ?2, 'suggested', 'detector', ?3, 0, 0)",
                    rusqlite::params![m, b, f64::from(s)],
                )?;
                Ok::<_, gallery_db::Error>(tx.last_insert_rowid())
            })
            .await
            .unwrap();
        ids.push(id);
    }
    let mut seen = Vec::new();
    let mut cursor = None;
    loop {
        let page = faces.suggestions(Some(b), 1, cursor).await.unwrap();
        seen.extend(page.items.iter().map(|f| f.id.0));
        match page.next {
            Some(c) => cursor = Some(c),
            None => break,
        }
        assert!(seen.len() <= ids.len(), "pages repeat: {seen:?}");
    }
    let mut want = ids.clone();
    want.sort();
    let mut got = seen.clone();
    got.sort();
    assert_eq!(got, want);
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_thresholds_re_evaluate_indexed_faces() {
    let strict = FacesSettings {
        thresholds: Thresholds {
            match_threshold: 0.999,
            auto_confirm_threshold: None,
            cluster_threshold: 0.999,
        },
        ..FacesSettings::default()
    };
    let env = Env::with(strict, Arc::new(FakeEngine::new())).await;
    let seed = one_face(&env, RED).await;
    let p = env.person("Ann").await;
    env.faces()
        .assign(seed, p, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    let near = one_face(&env, [200, 60, 60]).await;
    env.index().await;
    assert_eq!(
        env.faces()
            .face(near, gallery_types::Visibility::All)
            .await
            .unwrap()
            .state,
        FaceState::Detected
    );
    // Same data, default thresholds: the next pass re-evaluates every face.
    let relaxed = Env {
        settings: FacesSettings::default(),
        ..env
    };
    relaxed.index().await;
    let f = relaxed
        .faces()
        .face(near, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Suggested, Some(p)));
}

#[tokio::test(flavor = "multi_thread")]
async fn disabling_auto_confirmation_revises_automatic_decisions() {
    let auto = FacesSettings {
        thresholds: Thresholds {
            match_threshold: 0.9,
            auto_confirm_threshold: Some(0.995),
            cluster_threshold: 0.9,
        },
        ..FacesSettings::default()
    };
    let env = Env::with(auto.clone(), Arc::new(FakeEngine::new())).await;
    let seed = one_face(&env, RED).await;
    let p = env.person("Ann").await;
    env.faces()
        .assign(seed, p, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    let same = one_face(&env, RED).await;
    env.index().await;
    assert_eq!(
        env.faces()
            .face(same, gallery_types::Visibility::All)
            .await
            .unwrap()
            .state,
        FaceState::Confirmed
    );
    let manual = Env {
        settings: FacesSettings {
            thresholds: Thresholds {
                auto_confirm_threshold: None,
                ..auto.thresholds
            },
            ..auto
        },
        ..env
    };
    manual.index().await;
    let f = manual
        .faces()
        .face(same, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Suggested, Some(p)));
    // The human-confirmed seed is untouched.
    assert_eq!(
        manual
            .faces()
            .face(seed, gallery_types::Visibility::All)
            .await
            .unwrap()
            .state,
        FaceState::Confirmed
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn confirming_an_automatic_decision_makes_it_permanent() {
    let auto = FacesSettings {
        thresholds: Thresholds {
            match_threshold: 0.9,
            auto_confirm_threshold: Some(0.995),
            cluster_threshold: 0.9,
        },
        ..FacesSettings::default()
    };
    let env = Env::with(auto.clone(), Arc::new(FakeEngine::new())).await;
    let seed = one_face(&env, RED).await;
    let p = env.person("Ann").await;
    env.faces()
        .assign(seed, p, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    let same = one_face(&env, RED).await;
    env.index().await;
    let c = env
        .faces()
        .confirm(same, None, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    assert_eq!(c.state, FaceState::Confirmed);
    let auto_flag: bool = env
        .query(move |c| {
            c.query_row(
                "SELECT auto_confirmed FROM faces WHERE id = ?1",
                [same],
                |r| r.get(0),
            )
        })
        .await;
    assert!(!auto_flag);
    // Disabling auto-confirmation no longer touches it.
    let manual = Env {
        settings: FacesSettings {
            thresholds: Thresholds {
                auto_confirm_threshold: None,
                ..auto.thresholds
            },
            ..auto
        },
        ..env
    };
    manual.index().await;
    assert_eq!(
        manual
            .faces()
            .face(same, gallery_types::Visibility::All)
            .await
            .unwrap()
            .state,
        FaceState::Confirmed
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn faces_of_hidden_media_leave_the_people_views_until_unhidden() {
    let env = Env::new().await;
    let faces = env.faces();
    let cover = one_face(&env, RED).await;
    let other = one_face(&env, RED).await;
    let p = env.person("Ann").await;
    faces
        .assign(cover, p, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    faces
        .assign(other, p, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    faces
        .update_person(
            p,
            UpdatePersonRequest {
                cover_face_id: Some(Some(cover)),
                ..UpdatePersonRequest::default()
            },
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    let similar = one_face(&env, [230, 30, 25]).await;
    let mut blues = Vec::new();
    for _ in 0..4 {
        blues.push(one_face(&env, BLUE).await);
    }
    env.index().await;
    let f = faces
        .face(similar, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Suggested, Some(p)));
    let set_hidden = |ids: Vec<FaceId>, hidden: bool| {
        env.db.write(move |c| {
            for id in ids {
                c.execute(
                    "UPDATE media SET hidden = ?2 WHERE id = (SELECT media_id FROM faces WHERE id = ?1)",
                    gallery_db::rusqlite::params![id, hidden],
                )?;
            }
            Ok::<_, gallery_db::Error>(())
        })
    };

    // What the views show: (person faces, face count, suggestion count, cover,
    // suggestions, cluster sizes, faces of the blue cluster).
    type Shown = (
        Vec<FaceId>,
        u64,
        u64,
        Option<FaceId>,
        Vec<FaceId>,
        Vec<u64>,
        Vec<FaceId>,
    );
    let shown = || async {
        let mut person_faces: Vec<FaceId> = faces
            .person_faces(p, None, 100, None)
            .await
            .unwrap()
            .items
            .iter()
            .map(|f| f.id)
            .collect();
        person_faces.sort();
        let s = faces.person(p).await.unwrap().summary;
        // The list summary agrees with the detail one.
        let listed = faces
            .list_people(Default::default(), 100)
            .await
            .unwrap()
            .items;
        assert_eq!(listed, vec![s.clone()]);
        let suggestions: Vec<FaceId> = faces
            .suggestions(None, 100, None)
            .await
            .unwrap()
            .items
            .iter()
            .map(|f| f.id)
            .collect();
        let clusters = faces.clusters(100, None).await.unwrap().items;
        let sizes = clusters.iter().map(|c| c.size).collect();
        let mut members: Vec<FaceId> = match clusters.first() {
            Some(c) => faces
                .cluster_faces(c.id, 100, None)
                .await
                .unwrap()
                .items
                .iter()
                .map(|f| f.id)
                .collect(),
            None => Vec::new(),
        };
        members.sort();
        let shown: Shown = (
            person_faces,
            s.face_count,
            s.suggestion_count,
            s.cover_face_id,
            suggestions,
            sizes,
            members,
        );
        shown
    };
    let mut all_mine = vec![cover, other, similar];
    all_mine.sort();
    let before = shown().await;
    assert_eq!(
        before,
        (
            all_mine,
            2,
            1,
            Some(cover),
            vec![similar],
            vec![4],
            blues.clone()
        )
    );

    // Hidden: the cover's, the suggestion's and one cluster member's photos.
    set_hidden(vec![cover, similar, blues[0]], true)
        .await
        .unwrap();
    // A recognition pass while hidden changes nothing: the hidden confirmed face is
    // still a seed, the hidden suggestion stays.
    env.index().await;
    let f = faces
        .face(similar, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((f.state, f.person_id), (FaceState::Suggested, Some(p)));
    // Operations by face id still see the faces.
    let c = faces
        .face(cover, gallery_types::Visibility::All)
        .await
        .unwrap();
    assert_eq!((c.state, c.person_id), (FaceState::Confirmed, Some(p)));
    assert_eq!(
        shown().await,
        (
            vec![other],
            1,
            0,
            Some(other), // the automatic cover stands in for the hidden one
            vec![],
            vec![3],
            blues[1..].to_vec()
        )
    );

    // Every face of the person hidden: nothing to count, no cover.
    set_hidden(vec![other], true).await.unwrap();
    let (person_faces, face_count, suggestion_count, cover_shown, ..) = shown().await;
    assert_eq!(
        (person_faces, face_count, suggestion_count, cover_shown),
        (vec![], 0, 0, None)
    );

    // Unhidden: everything is back as it was, explicit cover included.
    set_hidden(vec![cover, other, similar, blues[0]], false)
        .await
        .unwrap();
    assert_eq!(shown().await, before);
}
