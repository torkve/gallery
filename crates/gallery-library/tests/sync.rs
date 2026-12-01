//! Phone-sync rules (`gallery_library::sync`): device scope, album membership with
//! claims (amendment 4), re-keying (amendment 7), deletions, cursor (amendment 5),
//! chunking and idempotency.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use gallery_db::rusqlite::{Connection, params};
use gallery_db::{Db, DbOptions, Migration, MigrationSet};
use gallery_library::ingest::ClientMapping;
use gallery_library::roots::{RootKind, ensure_root};
use gallery_library::settings::EventRules;
use gallery_library::sync::links::{LinkFacts, LinkKind, record_link_facts};
use gallery_library::sync::{Rules, SyncService};
use gallery_library::testing::MediaFixture;
use gallery_types::api::sync::{
    AlbumMapping, AssetDelta, AssetOutcome, AssetRejection, FavoriteMapping, SyncAssetsRequest,
};
use gallery_types::{DeviceId, MediaId, RootId, Timestamp};

const NOW: Timestamp = Timestamp::from_unix_ms(1_715_938_200_000);
const A: DeviceId = DeviceId(1);
const B: DeviceId = DeviceId(2);

const AUTH: MigrationSet = MigrationSet {
    namespace: "auth",
    migrations: &[Migration {
        version: 1,
        name: "init",
        sql: include_str!("../../gallery-auth/migrations/auth/0001_init.sql"),
    }],
};

const FACES: MigrationSet = MigrationSet {
    namespace: "faces",
    migrations: &[Migration {
        version: 1,
        name: "init",
        sql: include_str!("../../gallery-faces/migrations/faces/0001_init.sql"),
    }],
};

struct Env {
    _tmp: tempfile::TempDir,
    db: Db,
    root: RootId,
}

fn rules() -> Rules {
    Rules {
        propagate_deletions: true,
        max_deletions_per_call: 2,
        ..Rules::default()
    }
}

fn env() -> Env {
    let tmp = tempfile::tempdir().unwrap();
    let mut options = DbOptions::new(tmp.path().join("gallery.db"));
    options.readers = 2;
    let db = Db::open(
        &options,
        &[
            gallery_db::CORE_MIGRATIONS,
            AUTH,
            gallery_library::MIGRATIONS,
            gallery_library::geo::MIGRATIONS,
            FACES,
            gallery_library::sync::MIGRATIONS,
        ],
        NOW,
    )
    .unwrap();
    let root = tokio::task::block_in_place(|| db
        .write_blocking(|tx| -> gallery_library::Result<RootId> {
            tx.execute_batch(
                "INSERT INTO users (id, username, username_key, display_name, role, webauthn_user_id, created_at, updated_at) \
                 VALUES (1, 'anna', 'anna', 'Anna', 'admin', zeroblob(16), 1, 1); \
                 INSERT INTO devices (id, user_id, name, platform, public_key_jwk, jkt, scopes_json, created_at) \
                 VALUES (1, 1, 'a', 'android', '{}', 'jkt-a', '[\"sync\"]', 1), \
                        (2, 1, 'b', 'ios', '{}', 'jkt-b', '[\"sync\"]', 1);",
            )?;
            ensure_root(tx, Path::new("/lib"), RootKind::Library, NOW)
        }))
        .unwrap();
    Env {
        _tmp: tmp,
        db,
        root,
    }
}

impl Env {
    fn service(&self, rules: Rules) -> SyncService {
        SyncService::new(
            self.db.clone(),
            rules,
            EventRules::default(),
            jiff::tz::TimeZone::UTC,
        )
    }

    fn with<T: Send + 'static>(&self, f: impl FnOnce(&Connection) -> T + Send + 'static) -> T {
        tokio::task::block_in_place(|| {
            self.db
                .write_blocking(move |tx| -> gallery_library::Result<T> { Ok(f(tx)) })
                .unwrap()
        })
    }

    /// A media item uploaded (imported) by `device` as `local_id`.
    fn uploaded(&self, device: DeviceId, local_id: &str, name: &str) -> MediaId {
        let (root, local, name) = (self.root, local_id.to_owned(), name.to_owned());
        self.with(move |c| {
            let m = MediaFixture::new(root, format!("2024/{name}"))
                .taken("2024-05-17T10:00:00")
                .insert(c, NOW)
                .unwrap();
            link(c, device, &local, m);
            c.execute(
                "INSERT INTO import_rolls (started_at, source, user_id, device_id) VALUES (1, 'device', 1, ?1)",
                [device],
            )
            .unwrap();
            c.execute(
                "UPDATE media SET import_roll_id = last_insert_rowid() WHERE id = ?1",
                [m],
            )
            .unwrap();
            m
        })
    }

    fn tags_of(&self, m: MediaId) -> Vec<String> {
        self.with(move |c| {
            let mut s = c
                .prepare(
                    "SELECT t.name FROM media_tags mt JOIN tags t ON t.id = mt.tag_id \
                     WHERE mt.media_id = ?1 ORDER BY t.name",
                )
                .unwrap();
            s.query_map([m], |r| r.get(0))
                .unwrap()
                .collect::<Result<Vec<String>, _>>()
                .unwrap()
        })
    }

    fn col(&self, m: MediaId, col: &'static str) -> Option<i64> {
        self.with(move |c| {
            c.query_row(
                &format!("SELECT {col} FROM media WHERE id = ?1"),
                [m],
                |r| r.get(0),
            )
            .unwrap()
        })
    }
}

fn commit_cfg() -> gallery_library::ingest::CommitConfig {
    gallery_library::ingest::CommitConfig {
        events: EventRules::default(),
        mapping: ClientMapping::default(),
        faces_enabled: false,
    }
}

/// A provisional item: created by `device`'s import from a non-original resource
/// `variant` of asset `local_id`.
fn provisional(e: &Env, device: DeviceId, local_id: &str, variant: &str, name: &str) -> MediaId {
    let (root, local, name, variant) = (
        e.root,
        local_id.to_owned(),
        name.to_owned(),
        variant.to_owned(),
    );
    e.with(move |c| {
        let m = MediaFixture::new(root, format!("2024/{name}"))
            .taken("2024-05-17T10:00:00")
            .insert(c, NOW)
            .unwrap();
        c.execute(
            "INSERT INTO asset_links (device_id, local_id, variant, media_id, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, 1, 1)",
            params![device, local, variant, m],
        )
        .unwrap();
        c.execute(
            "INSERT INTO import_rolls (started_at, source, user_id, device_id) VALUES (1, 'device', 1, ?1)",
            [device],
        )
        .unwrap();
        c.execute(
            "UPDATE media SET import_roll_id = last_insert_rowid() WHERE id = ?1",
            [m],
        )
        .unwrap();
        m
    })
}

fn link(c: &Connection, device: DeviceId, local: &str, m: MediaId) {
    c.execute(
        "INSERT INTO asset_links (device_id, local_id, variant, media_id, created_at, updated_at) \
         VALUES (?1, ?2, 'original', ?3, 1, 1)",
        params![device, local, m],
    )
    .unwrap();
}

fn albums(local: &str, names: &[&str]) -> AssetDelta {
    AssetDelta {
        local_id: local.into(),
        albums: Some(names.iter().map(|s| (*s).to_owned()).collect()),
        ..AssetDelta::default()
    }
}

fn req(cursor: Option<&str>, assets: Vec<AssetDelta>) -> SyncAssetsRequest {
    SyncAssetsRequest {
        cursor: cursor.map(Into::into),
        assets,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_scope_and_outcomes() {
    let e = env();
    let s = e.service(rules());
    let mine = e.uploaded(A, "1", "a.jpg");
    let theirs = e.uploaded(B, "1", "b.jpg");
    let r = s
        .apply(
            A,
            req(
                Some("gen:1"),
                vec![
                    AssetDelta {
                        local_id: "1".into(),
                        favorite: Some(true),
                        ..AssetDelta::default()
                    },
                    AssetDelta {
                        local_id: "999".into(),
                        favorite: Some(true),
                        ..AssetDelta::default()
                    },
                ],
            ),
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.results[0].outcome, AssetOutcome::Applied);
    assert_eq!(r.results[0].media_id, Some(mine));
    assert_eq!(r.results[1].outcome, AssetOutcome::NotLinked);
    assert_eq!(r.cursor.as_deref(), Some("gen:1"));
    assert_eq!(e.col(mine, "rating"), Some(5));
    assert_eq!(
        e.col(theirs, "rating"),
        Some(0),
        "device B's item untouched"
    );
    // Idempotent.
    let r = s
        .apply(
            A,
            req(
                None,
                vec![AssetDelta {
                    local_id: "1".into(),
                    favorite: Some(true),
                    ..AssetDelta::default()
                }],
            ),
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.results[0].outcome, AssetOutcome::Unchanged);
    assert_eq!(r.cursor.as_deref(), Some("gen:1"), "absent cursor keeps it");
    assert_eq!(s.cursor(A).await.unwrap().as_deref(), Some("gen:1"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn favorite_false_only_undoes_own_change() {
    let e = env();
    let s = e.service(rules());
    let m = e.uploaded(A, "1", "a.jpg");
    e.with(move |c| {
        c.execute("UPDATE media SET rating = 5 WHERE id = ?1", [m])
            .unwrap()
    });
    let fav = |v| AssetDelta {
        local_id: "1".into(),
        favorite: Some(v),
        ..AssetDelta::default()
    };
    s.apply(
        A,
        req(None, vec![fav(true)]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    s.apply(
        A,
        req(None, vec![fav(false)]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.col(m, "rating"), Some(5), "the web's rating 5 stays");
    e.with(move |c| {
        c.execute("UPDATE media SET rating = 2 WHERE id = ?1", [m])
            .unwrap()
    });
    s.apply(
        A,
        req(None, vec![fav(true)]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.col(m, "rating"), Some(5));
    s.apply(
        A,
        req(None, vec![fav(false)]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(
        e.col(m, "rating"),
        Some(0),
        "the link's own favourite is undone"
    );
    let flagged = Rules {
        mapping: ClientMapping {
            favorite: FavoriteMapping::Flagged,
            ..ClientMapping::default()
        },
        ..rules()
    };
    let s = e.service(flagged);
    s.apply(
        A,
        req(None, vec![fav(true)]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.col(m, "flagged"), Some(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn album_claims_never_detach_foreign_attachments() {
    let e = env();
    let s = e.service(rules());
    let m = e.uploaded(A, "1", "a.jpg");
    e.with(move |c| link(c, B, "x", m));
    // The web UI attached Albums/Web before any phone reported it.
    e.with(move |c| {
        let (t, _) = gallery_library::tags::ensure_path(c, "Albums/Web", NOW).unwrap();
        gallery_library::tags::set_attached(
            c,
            &[t],
            &[m],
            true,
            gallery_types::Visibility::All,
            NOW,
        )
        .unwrap();
    });
    s.apply(
        A,
        req(None, vec![albums("1", &["Дача", "Web"])]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.tags_of(m), vec!["Web", "Дача"]);
    // Device B also has the item in Дача.
    s.apply(
        B,
        req(None, vec![albums("x", &["Дача"])]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    // A leaves both albums: Web (web-owned) stays, Дача stays while B reports it.
    let r = s
        .apply(
            A,
            req(None, vec![albums("1", &[])]),
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.results[0].outcome, AssetOutcome::Applied);
    assert_eq!(e.tags_of(m), vec!["Web", "Дача"]);
    // B leaves Дача: the sync-created attachment goes.
    s.apply(
        B,
        req(None, vec![albums("x", &[])]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.tags_of(m), vec!["Web"]);
    // A web detach of an album the phone still reports is not undone.
    s.apply(
        A,
        req(None, vec![albums("1", &["Лето"])]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.tags_of(m), vec!["Web", "Лето"]);
    e.with(move |c| {
        let (t, _) = gallery_library::tags::ensure_path(c, "Albums/Лето", NOW).unwrap();
        gallery_library::tags::set_attached(
            c,
            &[t],
            &[m],
            false,
            gallery_types::Visibility::All,
            NOW,
        )
        .unwrap();
        // ... and re-attached by the user: now the user's.
        gallery_library::tags::set_attached(
            c,
            &[t],
            &[m],
            true,
            gallery_types::Visibility::All,
            NOW,
        )
        .unwrap();
    });
    let r = s
        .apply(
            A,
            req(None, vec![albums("1", &["Лето"])]),
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.results[0].outcome, AssetOutcome::Unchanged);
    s.apply(
        A,
        req(None, vec![albums("1", &[])]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(
        e.tags_of(m),
        vec!["Web", "Лето"],
        "user's re-attachment kept"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn album_ids_and_renamed_tags() {
    let e = env();
    let s = e.service(rules());
    let m1 = e.uploaded(A, "1", "a.jpg");
    let m2 = e.uploaded(A, "2", "b.jpg");
    let with_ids = |local: &str, names: &[&str], ids: &[&str]| AssetDelta {
        album_ids: Some(ids.iter().map(|s| (*s).to_owned()).collect()),
        ..albums(local, names)
    };
    s.apply(
        A,
        req(None, vec![with_ids("1", &["Trip"], &["ALB-1"])]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    // The user renames the tag in the web UI; later members follow the renamed tag.
    e.with(|c| {
        c.execute(
            "UPDATE tags SET name = 'Trip 2024', name_key = 'trip 2024' WHERE name = 'Trip'",
            [],
        )
        .unwrap()
    });
    s.apply(
        A,
        req(None, vec![with_ids("2", &["Trip"], &["ALB-1"])]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.tags_of(m1), vec!["Trip 2024"]);
    assert_eq!(e.tags_of(m2), vec!["Trip 2024"]);
    // Malformed: ids not parallel to names.
    let r = s
        .apply(
            A,
            req(Some("c2"), vec![with_ids("1", &["A", "B"], &["x"])]),
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.results[0].outcome, AssetOutcome::Rejected);
    assert_eq!(r.results[0].reason, Some(AssetRejection::Invalid));
    assert_eq!(
        r.cursor, None,
        "a call with rejected items does not store its cursor"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deletions_cap_ownership_and_propagation() {
    let e = env();
    let m: Vec<MediaId> = (0..4)
        .map(|i| e.uploaded(A, &format!("{i}"), &format!("{i}.jpg")))
        .collect();
    // Item 3 is also linked by device B: A may not trash it.
    let m3 = m[3];
    e.with(move |c| link(c, B, "shared", m3));
    let del = |l: &str| AssetDelta {
        local_id: l.into(),
        deleted: true,
        ..AssetDelta::default()
    };
    // Propagation off: ignored, nothing trashed.
    let off = e.service(Rules {
        propagate_deletions: false,
        ..rules()
    });
    let r = off
        .apply(
            A,
            req(None, vec![del("0")]),
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.results[0].outcome, AssetOutcome::Ignored);
    assert_eq!(e.col(m[0], "trashed_at"), None);
    // Cap 2: the third deletion is rejected per item; the cursor is not stored.
    let s = e.service(rules());
    let r = s
        .apply(
            A,
            req(Some("g9"), vec![del("0"), del("3"), del("1"), del("2")]),
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    let outcomes: Vec<_> = r.results.iter().map(|r| r.outcome).collect();
    assert_eq!(
        outcomes,
        vec![
            AssetOutcome::Applied,
            AssetOutcome::Ignored,
            AssetOutcome::Rejected,
            AssetOutcome::Rejected
        ]
    );
    assert_eq!(r.results[2].reason, Some(AssetRejection::DeleteCapExceeded));
    assert!(e.col(m[0], "trashed_at").is_some());
    assert_eq!(
        e.col(m[3], "trashed_at"),
        None,
        "shared item never trashed by A"
    );
    assert_eq!(e.col(m[1], "trashed_at"), None);
    assert_eq!(r.cursor, None);
    let audits: i64 = e.with(|c| {
        c.query_row(
            "SELECT count(*) FROM audit_log WHERE action = 'device_deletion_propagated' AND device_id = 1",
            [],
            |r| r.get(0),
        )
        .unwrap()
    });
    assert_eq!(audits, 1);
    // The rest in the next call; repeating the first is unchanged.
    let r = s
        .apply(
            A,
            req(Some("g9"), vec![del("0"), del("1"), del("2")]),
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    let outcomes: Vec<_> = r.results.iter().map(|r| r.outcome).collect();
    assert_eq!(
        outcomes,
        vec![
            AssetOutcome::Unchanged,
            AssetOutcome::Applied,
            AssetOutcome::Rejected
        ],
        "deletions count against the cap in request order"
    );
    // Known content linked (not imported) by A is never trashed by A.
    let known = e.with({
        let root = e.root;
        move |c| {
            let k = MediaFixture::new(root, "2024/known.jpg")
                .insert(c, NOW)
                .unwrap();
            link(c, A, "k", k);
            k
        }
    });
    let r = s
        .apply(
            A,
            req(None, vec![del("k")]),
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.results[0].outcome, AssetOutcome::Ignored);
    assert_eq!(e.col(known, "trashed_at"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rekey_moves_links_and_replays() {
    let e = env();
    let s = e.service(rules());
    let m = e.uploaded(A, "1077", "a.jpg");
    s.apply(
        A,
        req(None, vec![albums("1077", &["Дача"])]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    let rk = AssetDelta {
        local_id: "48213".into(),
        replaces_local_id: Some("1077".into()),
        favorite: Some(true),
        ..AssetDelta::default()
    };
    let r = s
        .apply(
            A,
            req(None, vec![rk.clone()]),
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.results[0].outcome, AssetOutcome::Applied);
    assert_eq!(r.results[0].media_id, Some(m));
    // The old id is gone; the album membership moved (leaving the album detaches).
    let r = s
        .apply(
            A,
            req(
                None,
                vec![AssetDelta {
                    local_id: "1077".into(),
                    favorite: Some(false),
                    ..AssetDelta::default()
                }],
            ),
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.results[0].outcome, AssetOutcome::NotLinked);
    // Replay of the re-key: done, unchanged.
    let r = s
        .apply(A, req(None, vec![rk]), gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    assert_eq!(r.results[0].outcome, AssetOutcome::Unchanged);
    s.apply(
        A,
        req(None, vec![albums("48213", &[])]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert!(e.tags_of(m).is_empty());
    // Conflict: both ids linked to different media.
    let other = e.uploaded(A, "5", "b.jpg");
    let r = s
        .apply(
            A,
            req(
                None,
                vec![AssetDelta {
                    local_id: "5".into(),
                    replaces_local_id: Some("48213".into()),
                    ..AssetDelta::default()
                }],
            ),
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.results[0].reason, Some(AssetRejection::RekeyConflict));
    assert_ne!(other, m);
    // Device B cannot re-key A's link onto itself.
    let r = s
        .apply(
            B,
            req(
                None,
                vec![AssetDelta {
                    local_id: "mine".into(),
                    replaces_local_id: Some("5".into()),
                    hidden: Some(true),
                    ..AssetDelta::default()
                }],
            ),
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.results[0].outcome, AssetOutcome::NotLinked);
    assert_eq!(e.col(other, "hidden"), Some(0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edited_burst_location_and_chunks() {
    let e = env();
    let s = e.service(rules());
    let m = e.uploaded(A, "1", "a.jpg");
    let file = e.with(move |c| {
        c.execute(
            "INSERT INTO media_files (media_id, role, root_id, rel_path, size, format, created_at) \
             VALUES (?1, 'edited', 1, '2024/a_edited.jpg', 10, 'jpeg', 1)",
            [m],
        )
        .unwrap();
        let f = c.last_insert_rowid();
        c.execute(
            "UPDATE media SET current_file_id = ?2 WHERE id = ?1",
            params![m, f],
        )
        .unwrap();
        f
    });
    let d = |f: fn(&mut AssetDelta)| {
        let mut a = AssetDelta {
            local_id: "1".into(),
            ..AssetDelta::default()
        };
        f(&mut a);
        a
    };
    let r = s
        .apply(
            A,
            req(None, vec![d(|a| a.edited = Some(false))]),
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.results[0].outcome, AssetOutcome::Applied);
    assert_eq!(
        e.col(m, "current_file_id"),
        None,
        "reverted: the original renders"
    );
    s.apply(
        A,
        req(None, vec![d(|a| a.edited = Some(true))]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.col(m, "current_file_id"), Some(file));
    s.apply(
        A,
        req(
            None,
            vec![d(|a| {
                a.burst_id = Some("BURST-1".into());
                a.burst_picked = Some(true);
                a.location = Some(gallery_types::GeoPoint {
                    lat: 55.75,
                    lon: 37.61,
                    alt: None,
                });
            })],
        ),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.col(m, "flagged"), Some(1));
    let (burst, src): (Option<String>, Option<String>) = e.with(move |c| {
        c.query_row(
            "SELECT burst_id, location_source FROM media WHERE id = ?1",
            [m],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    });
    assert_eq!(burst.as_deref(), Some("BURST-1"));
    assert_eq!(src.as_deref(), Some("device"));
    s.apply(
        A,
        req(None, vec![d(|a| a.burst_picked = Some(false))]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.col(m, "flagged"), Some(0));
    // More items than one writer chunk: every result in order, cursor stored last.
    let n = gallery_library::sync::CHUNK * 2 + 7;
    let items: Vec<AssetDelta> = (0..n)
        .map(|i| AssetDelta {
            local_id: format!("missing-{i}"),
            hidden: Some(true),
            ..AssetDelta::default()
        })
        .collect();
    let r = s
        .apply(
            A,
            req(Some("big"), items),
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.results.len(), n);
    assert_eq!(r.results[n - 1].local_id, format!("missing-{}", n - 1));
    assert_eq!(r.cursor.as_deref(), Some("big"));
    // Too many items: whole-request failure.
    let items = vec![AssetDelta::default(); gallery_types::api::sync::MAX_SYNC_ASSETS + 1];
    assert!(
        s.apply(A, req(None, items), gallery_types::Visibility::All, NOW)
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn link_facts_on_known_content_and_event_mode() {
    let e = env();
    let m = e.with({
        let root = e.root;
        move |c| {
            MediaFixture::new(root, "2024/shotwell.jpg")
                .taken("2024-05-17T10:00:00")
                .insert(c, NOW)
                .unwrap()
        }
    });
    // A known answer links the content and applies the request's client_meta.
    e.with(move |c| {
        link(c, A, "77", m);
        let albums = vec!["Дача".to_owned()];
        record_link_facts(
            c,
            &ClientMapping::default(),
            &EventRules::default(),
            A,
            "77",
            m,
            &LinkFacts {
                albums: &albums,
                favorite: Some(true),
                ..LinkFacts::default()
            },
            LinkKind::Existing,
            NOW,
        )
        .unwrap();
    });
    assert_eq!(e.tags_of(m), vec!["Дача"]);
    assert_eq!(e.col(m, "rating"), Some(5));
    // ... and the later delta can undo exactly that.
    let s = e.service(rules());
    s.apply(
        A,
        req(
            None,
            vec![AssetDelta {
                favorite: Some(false),
                ..albums("77", &[])
            }],
        ),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert!(e.tags_of(m).is_empty());
    assert_eq!(e.col(m, "rating"), Some(0));

    // Event mode: an item the device only linked never changes its event
    // (DESIGN.md §10: moving it is the creator's) ...
    let ev = e.service(Rules {
        mapping: ClientMapping {
            album_mapping: AlbumMapping::Event,
            ..ClientMapping::default()
        },
        ..rules()
    });
    let known_event = e.with(move |c| {
        gallery_library::events::assign_auto_event(c, m, &EventRules::default(), NOW)
            .unwrap()
            .unwrap()
    });
    ev.apply(
        A,
        req(None, vec![albums("77", &["Отпуск"])]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.col(m, "event_id"), Some(known_event.0));
    // ... while the device's own upload moves into the album's event and back.
    let m = e.uploaded(A, "78", "own.jpg");
    let auto = e.with(move |c| {
        gallery_library::events::assign_auto_event(c, m, &EventRules::default(), NOW)
            .unwrap()
            .unwrap()
    });
    ev.apply(
        A,
        req(None, vec![albums("78", &["Отпуск"])]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    let in_album = e.col(m, "event_id").unwrap();
    assert_ne!(in_album, auto.0);
    let name: String = e.with(move |c| {
        c.query_row("SELECT name FROM events WHERE id = ?1", [in_album], |r| {
            r.get(0)
        })
        .unwrap()
    });
    assert_eq!(name, "Отпуск");
    ev.apply(
        A,
        req(None, vec![albums("78", &[])]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    let back = e.col(m, "event_id").unwrap();
    assert_ne!(back, in_album, "left the album event");
    let auto_flag: bool = e.with(move |c| {
        c.query_row("SELECT auto FROM events WHERE id = ?1", [back], |r| {
            r.get(0)
        })
        .unwrap()
    });
    assert!(auto_flag);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn album_event_stays_while_another_local_id_claims_it() {
    let e = env();
    let ev = e.service(Rules {
        mapping: ClientMapping {
            album_mapping: AlbumMapping::Event,
            ..ClientMapping::default()
        },
        ..rules()
    });
    // The creator device holds the same content under two local ids.
    let m = e.uploaded(A, "1", "a.jpg");
    e.with(move |c| link(c, A, "2", m));
    let auto = e.with(move |c| {
        gallery_library::events::assign_auto_event(c, m, &EventRules::default(), NOW)
            .unwrap()
            .unwrap()
    });
    ev.apply(
        A,
        req(
            None,
            vec![albums("1", &["Отпуск"]), albums("2", &["Отпуск"])],
        ),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    let in_album = e.col(m, "event_id").unwrap();
    assert_ne!(in_album, auto.0);
    ev.apply(
        A,
        req(None, vec![albums("1", &[])]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(
        e.col(m, "event_id"),
        Some(in_album),
        "local id 2 still puts it in the album"
    );
    ev.apply(
        A,
        req(None, vec![albums("2", &[])]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_ne!(
        e.col(m, "event_id"),
        Some(in_album),
        "the last claim is gone"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_favourite_stays_while_another_device_asserts_it() {
    let e = env();
    let s = e.service(rules());
    let m = e.uploaded(A, "1", "a.jpg");
    e.with(move |c| link(c, B, "b1", m));
    let fav = |l: &str, v| AssetDelta {
        local_id: l.into(),
        favorite: Some(v),
        ..AssetDelta::default()
    };
    s.apply(
        A,
        req(None, vec![fav("1", true)]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    s.apply(
        B,
        req(None, vec![fav("b1", true)]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    s.apply(
        A,
        req(None, vec![fav("1", false)]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.col(m, "rating"), Some(5), "B still marks it favourite");
    s.apply(
        B,
        req(None, vec![fav("b1", false)]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.col(m, "rating"), Some(0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relinked_asset_releases_its_old_albums() {
    let e = env();
    let s = e.service(rules());
    let m = e.uploaded(A, "1", "a.jpg");
    s.apply(
        A,
        req(None, vec![albums("1", &["Дача"])]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.tags_of(m), vec!["Дача"]);
    let other = e.with({
        let root = e.root;
        move |c| {
            let o = MediaFixture::new(root, "2024/other.jpg")
                .insert(c, NOW)
                .unwrap();
            gallery_library::ingest::commit::upsert_link(
                c,
                &commit_cfg(),
                A,
                "1",
                gallery_types::client_meta::ResourceRole::Original,
                None,
                o,
                NOW,
            )
            .unwrap();
            o
        }
    });
    assert!(
        e.tags_of(m).is_empty(),
        "the old item's claimed album tag is released"
    );
    s.apply(
        A,
        req(None, vec![albums("1", &["Дача"])]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(
        e.tags_of(other),
        vec!["Дача"],
        "and the album reaches the new item"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flag_shared_by_burst_pick_and_flagged_favourite() {
    let e = env();
    let s = e.service(Rules {
        mapping: ClientMapping {
            favorite: FavoriteMapping::Flagged,
            ..ClientMapping::default()
        },
        ..rules()
    });
    let m = e.uploaded(A, "1", "a.jpg");
    e.with(move |c| link(c, B, "b1", m));
    let d = |l: &str, f: fn(&mut AssetDelta)| {
        let mut a = AssetDelta {
            local_id: l.into(),
            ..AssetDelta::default()
        };
        f(&mut a);
        a
    };
    s.apply(
        A,
        req(None, vec![d("1", |a| a.burst_picked = Some(true))]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    s.apply(
        B,
        req(None, vec![d("b1", |a| a.favorite = Some(true))]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    s.apply(
        A,
        req(None, vec![d("1", |a| a.burst_picked = Some(false))]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(
        e.col(m, "flagged"),
        Some(1),
        "B's favourite still holds the flag"
    );
    s.apply(
        B,
        req(None, vec![d("b1", |a| a.favorite = Some(false))]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.col(m, "flagged"), Some(0));
}

fn fav(local: &str, on: bool) -> AssetDelta {
    AssetDelta {
        local_id: local.into(),
        favorite: Some(on),
        ..AssetDelta::default()
    }
}

/// A link re-pointed to another item takes its album memberships and favourite
/// assertion along (they were dropped before).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relink_moves_the_links_ownership_state() {
    let e = env();
    let s = e.service(rules());
    let m = e.uploaded(A, "1", "a.jpg");
    s.apply(
        A,
        req(
            None,
            vec![AssetDelta {
                favorite: Some(true),
                ..albums("1", &["Дача"])
            }],
        ),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(
        (e.tags_of(m), e.col(m, "rating")),
        (vec!["Дача".into()], Some(5))
    );
    let other = e.with({
        let root = e.root;
        move |c| {
            let o = MediaFixture::new(root, "2024/other.jpg")
                .insert(c, NOW)
                .unwrap();
            gallery_library::ingest::commit::upsert_link(
                c,
                &commit_cfg(),
                A,
                "1",
                gallery_types::client_meta::ResourceRole::Original,
                None,
                o,
                NOW,
            )
            .unwrap();
            o
        }
    });
    assert!(e.tags_of(m).is_empty(), "released on the old item");
    assert_eq!(
        e.col(m, "rating"),
        Some(0),
        "the link's favourite left the old item"
    );
    assert_eq!(e.tags_of(other), vec!["Дача"], "memberships moved at once");
    assert_eq!(e.col(other, "rating"), Some(5), "and so did the favourite");
    // The link still owns both: undoing them works on the new item.
    s.apply(
        A,
        req(
            None,
            vec![AssetDelta {
                favorite: Some(false),
                ..albums("1", &[])
            }],
        ),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert!(e.tags_of(other).is_empty());
    assert_eq!(e.col(other, "rating"), Some(0));
}

/// A favourite another device also asserts stays on the old item when one link moves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relink_keeps_values_other_links_hold() {
    let e = env();
    let s = e.service(rules());
    let m = e.uploaded(A, "1", "a.jpg");
    e.with(move |c| link(c, B, "b1", m));
    s.apply(
        A,
        req(None, vec![fav("1", true)]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    s.apply(
        B,
        req(None, vec![fav("b1", true)]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    let other = e.with({
        let root = e.root;
        move |c| {
            let o = MediaFixture::new(root, "2024/o.jpg")
                .insert(c, NOW)
                .unwrap();
            gallery_library::ingest::commit::upsert_link(
                c,
                &commit_cfg(),
                A,
                "1",
                gallery_types::client_meta::ResourceRole::Original,
                None,
                o,
                NOW,
            )
            .unwrap();
            o
        }
    });
    assert_eq!(e.col(m, "rating"), Some(5), "B still asserts it");
    assert_eq!(e.col(other, "rating"), Some(5));
}

/// The original of an asset is answered `known` (this device's own earlier item)
/// after its edited rendition had made a provisional item: the provisional item joins
/// the known one as its edited version, with its link state, and disappears.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provisional_item_is_absorbed_by_its_known_original() {
    let e = env();
    let s = e.service(rules());
    let known = e.uploaded(A, "old-id", "IMG_1.HEIC");
    let p = provisional(&e, A, "L", "edited", "IMG_E1.JPG");
    s.apply(
        A,
        req(
            None,
            vec![AssetDelta {
                favorite: Some(true),
                ..albums("L", &["Дача"])
            }],
        ),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.tags_of(p), vec!["Дача"]);
    e.with(move |c| {
        c.execute("UPDATE media SET title = 'Мост' WHERE id = ?1", [p])
            .unwrap();
    });
    let absorbed = e.with(move |c| {
        let cfg = commit_cfg();
        gallery_library::ingest::commit::upsert_link(
            c,
            &cfg,
            A,
            "L",
            gallery_types::client_meta::ResourceRole::Original,
            None,
            known,
            NOW,
        )
        .unwrap();
        gallery_library::ingest::commit::absorb_provisional(c, &cfg, A, "L", None, known, NOW)
            .unwrap()
    });
    assert_eq!(absorbed, vec![p]);
    let (exists, file_role, file_rel, current_is_it, links_to_known, deleted_logged): (
        bool,
        String,
        String,
        bool,
        i64,
        bool,
    ) = e.with(move |c| {
        let exists = c
            .query_row("SELECT count(*) FROM media WHERE id = ?1", [p], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
            > 0;
        let (role, rel, current): (String, String, bool) = c
            .query_row(
                "SELECT f.role, f.rel_path, m.current_file_id = f.id FROM media_files f \
                 JOIN media m ON m.id = f.media_id WHERE f.media_id = ?1",
                [known],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        let links: i64 = c
            .query_row(
                "SELECT count(*) FROM asset_links WHERE device_id = 1 AND local_id = 'L' AND media_id = ?1",
                [known],
                |r| r.get(0),
            )
            .unwrap();
        let logged: bool = c
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM change_log WHERE entity = 'media' AND entity_id = ?1 AND op = 'delete')",
                [p],
                |r| r.get(0),
            )
            .unwrap();
        (exists, role, rel, current, links, logged)
    });
    assert!(!exists, "the provisional item is gone");
    assert!(deleted_logged);
    assert_eq!(
        (file_role.as_str(), file_rel.as_str(), current_is_it),
        ("edited", "2024/IMG_E1.JPG", true),
        "its file is the known item's shown edited version"
    );
    assert_eq!(links_to_known, 2, "original and edited links of the asset");
    assert_eq!(e.tags_of(known), vec!["Дача"], "album membership followed");
    assert_eq!(e.col(known, "rating"), Some(5), "favourite followed");
    let title: Option<String> = e.with(move |c| {
        c.query_row("SELECT title FROM media WHERE id = ?1", [known], |r| {
            r.get(0)
        })
        .unwrap()
    });
    assert_eq!(title.as_deref(), Some("Мост"));
    let ignored: i64 = e.with(|c| {
        c.query_row("SELECT count(*) FROM ignored_hashes", [], |r| r.get(0))
            .unwrap()
    });
    assert_eq!(ignored, 0, "absorbing is not a removal");
}

/// Device authority: a provisional item is absorbed only into an item this device
/// created, and only when no other device links it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provisional_item_stays_when_the_known_item_is_not_the_devices() {
    let e = env();
    let theirs = e.uploaded(B, "b-orig", "IMG_2.HEIC");
    let p = provisional(&e, A, "L", "edited", "IMG_E2.JPG");
    let absorbed = e.with(move |c| {
        let cfg = commit_cfg();
        gallery_library::ingest::commit::upsert_link(
            c,
            &cfg,
            A,
            "L",
            gallery_types::client_meta::ResourceRole::Original,
            None,
            theirs,
            NOW,
        )
        .unwrap();
        gallery_library::ingest::commit::absorb_provisional(c, &cfg, A, "L", None, theirs, NOW)
            .unwrap()
    });
    assert!(absorbed.is_empty());
    assert_eq!(e.col(p, "id"), Some(p.0), "the provisional item stays");
    let files: i64 = e.with(move |c| {
        c.query_row(
            "SELECT count(*) FROM media_files WHERE media_id = ?1",
            [theirs],
            |r| r.get(0),
        )
        .unwrap()
    });
    assert_eq!(files, 0, "nothing is attached to the other device's item");

    // Own known item, but another device links the provisional one: it stays too.
    let mine = e.uploaded(A, "a-orig", "IMG_3.HEIC");
    let p2 = provisional(&e, A, "L3", "edited", "IMG_E3.JPG");
    e.with(move |c| link(c, B, "b3", p2));
    let absorbed = e.with(move |c| {
        let cfg = commit_cfg();
        gallery_library::ingest::commit::absorb_provisional(c, &cfg, A, "L3", None, mine, NOW)
            .unwrap()
    });
    assert!(absorbed.is_empty());
    assert_eq!(e.col(p2, "id"), Some(p2.0));
}

/// Re-keying merges the old link's state into a state row the new id already has.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rekey_merges_link_state() {
    let e = env();
    let m = e.uploaded(A, "old", "a.jpg");
    e.with(move |c| {
        link(c, A, "new", m);
        c.execute_batch(
            "INSERT INTO asset_link_state (device_id, local_id, live_photo_id, burst_id, favorite_set, burst_flagged, updated_at) \
             VALUES (1, 'old', 'live-1', NULL, 1, 0, 1), (1, 'new', NULL, 'burst-9', 0, 1, 1); \
             UPDATE asset_links SET cloud_id = 'cloud-1' WHERE device_id = 1 AND local_id = 'old';",
        )
        .unwrap();
        gallery_library::sync::links::merge_rekeyed_state(c, A, "old", "new", NOW).unwrap();
    });
    let st = e.with(|c| gallery_library::sync::links::state(c, A, "new").unwrap());
    assert_eq!(st.live_photo_id.as_deref(), Some("live-1"));
    assert_eq!(st.burst_id.as_deref(), Some("burst-9"));
    assert!(st.favorite_set && st.burst_flagged);
    let cloud: Option<String> = e.with(|c| {
        c.query_row(
            "SELECT cloud_id FROM asset_links WHERE device_id = 1 AND local_id = 'new'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    });
    assert_eq!(cloud.as_deref(), Some("cloud-1"));
}

/// Favourite mapped to the flag: a link holding both the favourite and the
/// picked-frame assertion keeps both through a relink, so dropping only the favourite
/// later leaves the flag up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relink_keeps_both_flag_assertions() {
    let e = env();
    let mapping = ClientMapping {
        favorite: FavoriteMapping::Flagged,
        ..ClientMapping::default()
    };
    let s = e.service(Rules {
        mapping: mapping.clone(),
        ..rules()
    });
    let m = e.uploaded(A, "1", "a.jpg");
    s.apply(
        A,
        req(
            None,
            vec![AssetDelta {
                favorite: Some(true),
                burst_id: Some("b".into()),
                burst_picked: Some(true),
                ..AssetDelta::default()
            }]
            .into_iter()
            .map(|d| AssetDelta {
                local_id: "1".into(),
                ..d
            })
            .collect(),
        ),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.col(m, "flagged"), Some(1));
    let other = e.uploaded(A, "2", "o.jpg");
    e.with(move |c| {
        let cfg = gallery_library::ingest::CommitConfig {
            mapping,
            ..commit_cfg()
        };
        gallery_library::ingest::commit::upsert_link(
            c,
            &cfg,
            A,
            "1",
            gallery_types::client_meta::ResourceRole::Original,
            None,
            other,
            NOW,
        )
        .unwrap();
    });
    assert_eq!(
        (e.col(m, "flagged"), e.col(other, "flagged")),
        (Some(0), Some(1))
    );
    let st = e.with(|c| gallery_library::sync::links::state(c, A, "1").unwrap());
    assert!(st.favorite_set && st.burst_flagged, "{st:?}");
    s.apply(
        A,
        req(None, vec![fav("1", false)]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(
        e.col(other, "flagged"),
        Some(1),
        "the picked frame still holds it"
    );
}

/// After absorption the moved favourite still belongs to the link: unfavouriting on
/// the phone lowers it on the known item.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn absorbed_favourite_stays_owned_by_the_link() {
    let e = env();
    let s = e.service(rules());
    let known = e.uploaded(A, "old-id", "IMG_4.HEIC");
    let p = provisional(&e, A, "L", "edited", "IMG_E4.JPG");
    s.apply(
        A,
        req(None, vec![fav("L", true)]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.col(p, "rating"), Some(5));
    e.with(move |c| {
        let cfg = commit_cfg();
        gallery_library::ingest::commit::upsert_link(
            c,
            &cfg,
            A,
            "L",
            gallery_types::client_meta::ResourceRole::Original,
            None,
            known,
            NOW,
        )
        .unwrap();
        gallery_library::ingest::commit::absorb_provisional(c, &cfg, A, "L", None, known, NOW)
            .unwrap();
    });
    assert_eq!(e.col(known, "rating"), Some(5));
    s.apply(
        A,
        req(None, vec![fav("L", false)]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(
        e.col(known, "rating"),
        Some(0),
        "the link's favourite is undone"
    );
}

/// A Live Photo movie uploaded first under its own local id pairs with the known
/// original by the Live Photo id and becomes its `live_movie` file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provisional_live_movie_is_absorbed_by_live_photo_id() {
    let e = env();
    let known = e.uploaded(A, "photo-old", "IMG_5.HEIC");
    let p = provisional(&e, A, "movie", "live_movie", "IMG_5.MOV");
    e.with(move |c| {
        c.execute(
            "UPDATE media SET kind = 'video', format = 'mov' WHERE id = ?1",
            [p],
        )
        .unwrap();
        c.execute(
            "INSERT INTO asset_link_state (device_id, local_id, live_photo_id, updated_at) \
             VALUES (1, 'movie', 'live-5', 1)",
            [],
        )
        .unwrap();
    });
    let absorbed = e.with(move |c| {
        let cfg = commit_cfg();
        gallery_library::ingest::commit::upsert_link(
            c,
            &cfg,
            A,
            "photo",
            gallery_types::client_meta::ResourceRole::Original,
            None,
            known,
            NOW,
        )
        .unwrap();
        gallery_library::ingest::commit::absorb_provisional(
            c,
            &cfg,
            A,
            "photo",
            Some("live-5"),
            known,
            NOW,
        )
        .unwrap()
    });
    assert_eq!(absorbed, vec![p]);
    let (role, current): (String, Option<i64>) = e.with(move |c| {
        c.query_row(
            "SELECT f.role, m.current_file_id FROM media_files f JOIN media m ON m.id = f.media_id \
             WHERE f.media_id = ?1",
            [known],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    });
    assert_eq!(role, "live_movie");
    assert_eq!(
        current, None,
        "a movie does not change what the photo shows"
    );
}

/// The production order on a `known` original carrying `favorite: true`: the
/// provisional item is absorbed first, then the original's facts are recorded; the
/// link keeps owning the favourite, so a later phone un-favourite lowers it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn known_original_favourite_after_absorb_stays_owned() {
    let e = env();
    let s = e.service(rules());
    let known = e.uploaded(A, "old-id", "IMG_6.HEIC");
    let _p = provisional(&e, A, "L", "edited", "IMG_E6.JPG");
    e.with(move |c| {
        let cfg = commit_cfg();
        gallery_library::ingest::commit::upsert_link(
            c,
            &cfg,
            A,
            "L",
            gallery_types::client_meta::ResourceRole::Original,
            None,
            known,
            NOW,
        )
        .unwrap();
        gallery_library::ingest::commit::absorb_provisional(c, &cfg, A, "L", None, known, NOW)
            .unwrap();
        let facts = gallery_library::sync::links::LinkFacts {
            albums: &[],
            album_ids: &[],
            favorite: Some(true),
            hidden: None,
            burst_id: None,
            burst_picked: None,
            live_photo_id: None,
        };
        gallery_library::sync::links::record_link_facts(
            c,
            &cfg.mapping,
            &cfg.events,
            A,
            "L",
            known,
            &facts,
            gallery_library::sync::links::LinkKind::Existing,
            NOW,
        )
        .unwrap();
    });
    assert_eq!(e.col(known, "rating"), Some(5));
    s.apply(
        A,
        req(None, vec![fav("L", false)]),
        gallery_types::Visibility::All,
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(e.col(known, "rating"), Some(0), "the link still owns it");
}
