//! Index usage and latency on a generated 50 000-item library, and keyset stability
//! while rows are inserted between pages.

mod common;

use std::time::{Duration, Instant};

use common::*;
use gallery_db::rusqlite::{Connection, params};
use gallery_library::query::{self, FilterParams, MediaFilter};
use gallery_library::{events, tags};
use gallery_types::api::media::{BucketsQuery, FoldersQuery, MediaListQuery, MediaSort, SortOrder};
use gallery_types::{EventId, MediaId, RootId, TagId, Timestamp};

const ITEMS: i64 = 50_000;
/// Generous bound for one query in an unoptimised test build.
const BUDGET: Duration = Duration::from_secs(3);

/// Deterministic pseudo-random numbers (xorshift).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const WORDS: [&str; 8] = [
    "Дача",
    "Море",
    "Лес",
    "Город",
    "Ёлка",
    "Summer",
    "Café",
    "Ночь",
];

fn generate(conn: &Connection, root: RootId) {
    let tx = conn.unchecked_transaction().unwrap();
    let mut rng = Rng(0x5eed_1234_abcd_0001);
    // 260 tags: 20 roots with 12 children each.
    for r in 0..20 {
        tx.execute(
            "INSERT INTO tags (name, name_key, created_at) VALUES (?1, ?2, 0)",
            params![format!("Корень {r}"), format!("корень {r}")],
        )
        .unwrap();
        let parent = tx.last_insert_rowid();
        for c in 0..12 {
            let name = format!("{} {c}", WORDS[(r + c) % WORDS.len()]);
            tx.execute(
                "INSERT INTO tags (parent_id, name, name_key, created_at) VALUES (?1, ?2, ?3, 0)",
                params![parent, name, gallery_types::tags::name_key(&name)],
            )
            .unwrap();
        }
    }
    for e in 0..800 {
        tx.execute(
            "INSERT INTO events (name, created_at, updated_at) VALUES (?1, 0, 0)",
            [format!("{} {e}", WORDS[e % WORDS.len()])],
        )
        .unwrap();
    }
    let base = "2010-01-01T00:00:00Z"
        .parse::<Timestamp>()
        .unwrap()
        .as_unix_ms();
    let mut ins = tx
        .prepare(
            "INSERT INTO media (kind, root_id, rel_path, file_name, size, format, taken_utc, \
                 taken_offset_min, taken_local, imported_at, event_id, title, rating, flagged, \
                 hidden, trashed_at, lat, lon, location_source) \
             VALUES ('photo', ?1, ?2, ?3, 1000, 'jpeg', ?4, CASE WHEN ?4 IS NULL THEN NULL ELSE 0 END, \
                 ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        )
        .unwrap();
    let mut tag = tx
        .prepare("INSERT OR IGNORE INTO media_tags (media_id, tag_id) VALUES (?1, ?2)")
        .unwrap();
    for i in 0..ITEMS {
        let dated = rng.below(50) != 0;
        let t = base + (rng.below(15 * 365 * 86_400) as i64) * 1000;
        let (utc, local) = if dated {
            let dt = Timestamp::from_unix_ms(t).to_offset_date_time().unwrap();
            let local = format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
                dt.year(),
                u8::from(dt.month()),
                dt.day(),
                dt.hour(),
                dt.minute(),
                dt.second()
            );
            (Some(t), Some(local))
        } else {
            (None, None)
        };
        let name = format!("IMG_{i:06}.JPG");
        let located = rng.below(3) == 0;
        let (lat, lon, src) = if located {
            (
                Some(rng.below(18_000) as f64 / 100.0 - 90.0),
                Some(rng.below(36_000) as f64 / 100.0 - 180.0),
                Some("exif"),
            )
        } else {
            (None, None, None)
        };
        ins.execute(params![
            root,
            format!("{}/{:02}/{name}", 2010 + i % 15, 1 + (i / 15) % 12),
            name,
            utc,
            local,
            base + i * 1000,
            (rng.below(10) != 0).then(|| 1 + rng.below(800) as i64),
            (rng.below(10) == 0).then(|| format!("{} {i}", WORDS[(i % 8) as usize])),
            rng.below(7) as i64 - 1,
            rng.below(20) == 0,
            rng.below(50) == 0,
            (rng.below(100) == 0).then_some(base),
            lat,
            lon,
            src,
        ])
        .unwrap();
        let id = tx.last_insert_rowid();
        for _ in 0..rng.below(3) {
            tag.execute(params![id, 1 + rng.below(260) as i64]).unwrap();
        }
    }
    drop(ins);
    drop(tag);
    // A few missing files (Shotwell's "offline"), so `media_offline` is selective.
    tx.execute("UPDATE media SET offline = 1 WHERE id % 97 = 0", [])
        .unwrap();
    // Origins: most items from a Shotwell roll, some found by reconcile (a third of
    // those adopted by Shotwell), one in 50 uploaded by a phone.
    tx.execute_batch(
        "INSERT INTO users (id, username, username_key, display_name, role, webauthn_user_id, created_at, updated_at) \
         VALUES (1, 'anna', 'anna', 'Anna', 'admin', zeroblob(16), 1, 1); \
         INSERT INTO devices (id, user_id, name, platform, public_key_jwk, jkt, scopes_json, created_at) \
         VALUES (1, 1, 'Pixel 8', 'android', '{}', 'jkt-1', '[\"sync\"]', 1); \
         INSERT INTO import_rolls (id, started_at, source) VALUES (1, 0, 'shotwell'), (2, 0, 'reconcile'); \
         INSERT INTO import_rolls (id, started_at, source, user_id, device_id) VALUES (3, 0, 'device', 1, 1); \
         UPDATE media SET import_roll_id = CASE WHEN id % 50 = 0 THEN 3 WHEN id % 7 = 0 THEN 2 ELSE 1 END; \
         UPDATE media SET shotwell_kind = 'photo', shotwell_id = id WHERE import_roll_id = 1 OR id % 21 = 0;",
    )
    .unwrap();
    tx.execute_batch("ANALYZE").unwrap();
    tx.commit().unwrap();
}

fn timed<T>(what: &str, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let v = f();
    let took = start.elapsed();
    eprintln!("{what}: {took:?}");
    assert!(took < BUDGET, "{what} took {took:?}");
    v
}

fn plan(conn: &Connection, filter: &MediaFilter, sort: MediaSort, order: SortOrder) -> String {
    query::explain_list(conn, filter, sort, order)
        .unwrap()
        .join("\n")
}

fn filter(conn: &Connection, f: impl FnOnce(&mut FilterParams)) -> MediaFilter {
    let mut p = FilterParams::default();
    f(&mut p);
    MediaFilter::resolve(conn, &p, gallery_types::Visibility::All).unwrap()
}

#[test]
fn indexes_are_used_and_queries_are_fast_on_50k_items() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = Connection::open(dir.path().join("big.db")).unwrap();
    gallery_db::connection::apply_pragmas(
        &conn,
        gallery_db::Access::ReadWrite,
        Duration::from_secs(5),
    )
    .unwrap();
    gallery_db::migrate(&mut conn, &migrations(), NOW).unwrap();
    let root = gallery_library::roots::ensure_root(
        &conn,
        std::path::Path::new("/lib"),
        gallery_library::roots::RootKind::Library,
        NOW,
    )
    .unwrap();
    generate(&conn, root);

    // The timeline (default sort) walks the (taken_utc, id) index without sorting.
    let all = MediaFilter::all();
    let p = plan(&conn, &all, MediaSort::Taken, SortOrder::Desc);
    assert!(p.contains("media_taken"), "{p}");
    assert!(!p.contains("TEMP B-TREE"), "{p}");
    let p = plan(&conn, &all, MediaSort::Taken, SortOrder::Asc);
    assert!(
        p.contains("media_taken") && !p.contains("TEMP B-TREE"),
        "{p}"
    );
    let p = plan(&conn, &all, MediaSort::Imported, SortOrder::Desc);
    assert!(
        p.contains("media_imported") && !p.contains("TEMP B-TREE"),
        "{p}"
    );
    let by_event = filter(&conn, |p| p.event = Some(EventId(7)));
    let p = plan(&conn, &by_event, MediaSort::Taken, SortOrder::Desc);
    assert!(p.contains("media_event"), "{p}");
    let by_tag = filter(&conn, |p| p.tag = Some(TagId(1)));
    let p = plan(&conn, &by_tag, MediaSort::Taken, SortOrder::Desc);
    assert!(p.contains("media_tags_tag"), "{p}");
    let flagged = filter(&conn, |p| p.flagged = Some(true));
    let p = plan(&conn, &flagged, MediaSort::Taken, SortOrder::Desc);
    assert!(p.contains("media_flagged"), "{p}");
    let offline = filter(&conn, |p| p.offline = Some(true));
    let p = plan(&conn, &offline, MediaSort::Taken, SortOrder::Desc);
    assert!(p.contains("media_offline"), "{p}");
    let bbox = filter(&conn, |p| p.bbox = Some("10,40,30,60".parse().unwrap()));
    let p = plan(&conn, &bbox, MediaSort::Taken, SortOrder::Desc);
    assert!(p.contains("VIRTUAL TABLE INDEX"), "R*Tree is searched: {p}");

    // Latencies: first page, a deep page, filters, free text, buckets, trees.
    let first = timed("first page", || {
        query::list_media(
            &conn,
            &MediaListQuery::default(),
            gallery_types::Visibility::All,
        )
        .unwrap()
    });
    assert_eq!(first.items.len(), 100);
    let mut q = MediaListQuery {
        limit: Some(500),
        ..Default::default()
    };
    for _ in 0..20 {
        let page = timed("page", || {
            query::list_media(&conn, &q, gallery_types::Visibility::All).unwrap()
        });
        q.cursor = page.next;
    }
    for (what, p) in [
        (
            "tag",
            FilterParams {
                tag: Some(TagId(3)),
                ..Default::default()
            },
        ),
        (
            "event",
            FilterParams {
                event: Some(EventId(9)),
                ..Default::default()
            },
        ),
        (
            "text",
            FilterParams {
                q: Some("ёлка".into()),
                ..Default::default()
            },
        ),
        (
            "text2",
            FilterParams {
                q: Some("дача 1".into()),
                ..Default::default()
            },
        ),
        (
            "bbox",
            FilterParams {
                bbox: Some("10,40,30,60".parse().unwrap()),
                ..Default::default()
            },
        ),
        (
            "rating",
            FilterParams {
                rating_min: Some(gallery_types::Rating::MAX),
                ..Default::default()
            },
        ),
        (
            "origin shotwell",
            FilterParams {
                origin: Some(gallery_types::MediaOrigin::Shotwell),
                ..Default::default()
            },
        ),
        (
            "origin device",
            FilterParams {
                origin: Some(gallery_types::MediaOrigin::Device),
                origin_device: Some(gallery_types::DeviceId(1)),
                ..Default::default()
            },
        ),
    ] {
        let f = MediaFilter::resolve(&conn, &p, gallery_types::Visibility::All).unwrap();
        let page = timed(what, || {
            query::list(&conn, &f, MediaSort::Taken, SortOrder::Desc, 100, None).unwrap()
        });
        assert!(!page.items.is_empty(), "{what}");
    }
    for sort in [MediaSort::Title, MediaSort::FileName, MediaSort::Rating] {
        timed("other sorts", || {
            query::list(&conn, &all, sort, SortOrder::Asc, 100, None).unwrap()
        });
    }
    let b = timed("buckets", || {
        query::buckets(
            &conn,
            &BucketsQuery::default(),
            gallery_types::Visibility::All,
        )
        .unwrap()
    });
    assert!(b.buckets.len() > 100);
    let f = timed("folder tree", || {
        query::folders(
            &conn,
            &FoldersQuery::default(),
            gallery_types::Visibility::All,
        )
        .unwrap()
    });
    // 15 years × 12 months, the years and the root.
    assert_eq!(f.folders.len(), 15 * 12 + 15 + 1);
    let page = timed("folder page", || {
        query::list_media(
            &conn,
            &MediaListQuery {
                folder_root: Some(root),
                folder: Some("2017/05".into()),
                ..Default::default()
            },
            gallery_types::Visibility::All,
        )
        .unwrap()
    });
    assert_eq!(page.items.len(), 100);
    let t = timed("tag tree", || tags::list(&conn).unwrap());
    assert_eq!(t.len(), 260);
    assert!(t[0].total_count >= t[0].media_count);
    let e = timed("events", || {
        events::list(&conn, None, SortOrder::Desc, 100, None).unwrap()
    });
    assert_eq!(e.items.len(), 100);
    timed("event search", || {
        events::list(&conn, Some("ДАЧА"), SortOrder::Desc, 100, None).unwrap()
    });
}

#[tokio::test]
async fn pages_stay_stable_while_rows_are_inserted() {
    let dir = tempfile::tempdir().unwrap();
    let db = db(dir.path());
    let root = db
        .write(|tx| {
            gallery_library::roots::ensure_root(
                tx,
                std::path::Path::new("/lib"),
                gallery_library::roots::RootKind::Library,
                NOW,
            )
        })
        .await
        .unwrap();
    let original: Vec<MediaId> = db
        .write(move |tx| {
            (0..300)
                .map(|i| {
                    let mut f =
                        gallery_library::testing::MediaFixture::new(root, format!("o/{i}.jpg"));
                    if i % 10 != 0 {
                        f = f.taken(&format!("2024-01-{:02}T{:02}:00:00", 1 + i % 28, i % 24));
                    }
                    f.insert(tx, NOW)
                })
                .collect::<Result<Vec<_>, gallery_library::Error>>()
        })
        .await
        .unwrap();
    let mut seen = Vec::new();
    let mut q = MediaListQuery {
        limit: Some(37),
        ..Default::default()
    };
    let mut round = 0;
    loop {
        let qq = q.clone();
        let page = db
            .read(move |tx| query::list_media(tx, &qq, gallery_types::Visibility::All))
            .await
            .unwrap();
        seen.extend(page.items.iter().map(|s| (s.id, s.taken_at.map(|t| t.utc))));
        // New rows land before, inside and after the remaining range.
        round += 1;
        db.write(move |tx| {
            for (j, t) in [
                "2023-06-01T00:00:00",
                "2024-01-15T12:30:00",
                "2025-01-01T00:00:00",
            ]
            .iter()
            .enumerate()
            {
                gallery_library::testing::MediaFixture::new(root, format!("n/{round}-{j}.jpg"))
                    .taken(t)
                    .insert(tx, NOW)?;
            }
            gallery_library::testing::MediaFixture::new(root, format!("n/{round}-u.jpg"))
                .insert(tx, NOW)
                .map(|_| ())
        })
        .await
        .unwrap();
        match page.next {
            Some(c) => q.cursor = Some(c),
            None => break,
        }
    }
    let ids: Vec<MediaId> = seen.iter().map(|(id, _)| *id).collect();
    let unique: std::collections::BTreeSet<MediaId> = ids.iter().copied().collect();
    assert_eq!(unique.len(), ids.len(), "no item is returned twice");
    for id in &original {
        assert!(unique.contains(id), "item {id} was skipped");
    }
    // Order: capture time descending, then undated items.
    let keys: Vec<Option<Timestamp>> = seen.iter().map(|(_, t)| *t).collect();
    let first_undated = keys.iter().position(Option::is_none).unwrap();
    assert!(keys[first_undated..].iter().all(Option::is_none));
    assert!(keys[..first_undated].windows(2).all(|w| w[0] >= w[1]));
}
