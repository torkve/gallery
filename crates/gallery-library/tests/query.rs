//! The query builder: filters, the search AST, sorting, keyset pagination, buckets.

mod common;

use common::*;
use gallery_db::rusqlite::{Connection, params};
use gallery_library::Error;
use gallery_library::query::{self, MediaFilter};
use gallery_library::searches;
use gallery_library::testing::{MediaFixture, insert_roll};
use gallery_types::api::common::Cursor;
use gallery_types::api::media::{
    BucketBy, BucketsQuery, FoldersQuery, MediaListQuery, MediaSort, SortOrder,
};
use gallery_types::api::searches::CreateSearchRequest;
use gallery_types::search::{Cmp, DateCmp, KindFilter, TextField, TextMode};
use gallery_types::{BBox, EventId, MediaFormat, MediaId, MediaKind, Rating, SearchQuery, TagId};

fn list(conn: &Connection, q: MediaListQuery) -> Vec<i64> {
    ids(&query::list_media(conn, &q, gallery_types::Visibility::All)
        .unwrap()
        .items)
}

fn search(conn: &Connection, q: SearchQuery) -> Vec<i64> {
    let mut v = ids(&query::list(
        conn,
        &MediaFilter::search(q),
        MediaSort::Taken,
        SortOrder::Asc,
        500,
        None,
    )
    .unwrap()
    .items);
    v.sort_unstable();
    v
}

fn text(field: TextField, mode: TextMode, value: &str) -> SearchQuery {
    SearchQuery::Text {
        field,
        mode,
        value: value.into(),
    }
}

/// Walks every page and returns the ids in order.
fn walk(conn: &Connection, mut q: MediaListQuery, limit: u32) -> Vec<i64> {
    q.limit = Some(limit);
    let mut out = Vec::new();
    loop {
        let page = query::list_media(conn, &q, gallery_types::Visibility::All).unwrap();
        assert!(page.items.len() <= limit as usize);
        out.extend(ids(&page.items));
        match page.next {
            Some(c) => q.cursor = Some(c),
            None => break,
        }
    }
    out
}

#[test]
fn default_listing_hides_trash_and_hidden_and_puts_undated_last() {
    let (conn, root) = conn();
    let a = photo(&conn, root, "a.jpg", Some("2024-01-01T10:00:00"));
    let b = photo(&conn, root, "b.jpg", Some("2024-03-01T10:00:00"));
    let undated = photo(&conn, root, "c.jpg", None);
    let mut t = MediaFixture::new(root, "t.jpg").taken("2024-02-01T00:00:00");
    t.trashed_at = Some(NOW);
    let trashed = t.insert(&conn, NOW).unwrap();
    let mut h = MediaFixture::new(root, "h.jpg").taken("2024-02-02T00:00:00");
    h.hidden = true;
    let hidden = h.insert(&conn, NOW).unwrap();

    assert_eq!(
        list(&conn, MediaListQuery::default()),
        vec![b.0, a.0, undated.0]
    );
    let asc = MediaListQuery {
        order: Some(SortOrder::Asc),
        ..Default::default()
    };
    assert_eq!(list(&conn, asc), vec![a.0, b.0, undated.0]);
    let trash = MediaListQuery {
        trash: Some(true),
        ..Default::default()
    };
    assert_eq!(list(&conn, trash), vec![trashed.0]);
    let with_hidden = MediaListQuery {
        hidden: Some(gallery_types::api::media::HiddenFilter::Include),
        ..Default::default()
    };
    assert_eq!(
        list(&conn, with_hidden),
        vec![b.0, hidden.0, a.0, undated.0]
    );
}

#[test]
fn keyset_pages_cover_everything_once_in_every_sort() {
    let (conn, root) = conn();
    let mut all = Vec::new();
    for i in 0..23 {
        let mut f = MediaFixture::new(root, format!("d/IMG_{:02}.JPG", i % 7 + i / 7 * 10));
        if i % 4 != 0 {
            // Repeated timestamps exercise the id tie-breaker.
            f = f.taken(&format!("2024-01-{:02}T12:00:00", 1 + i % 5));
        }
        f.rating = (i % 6) as i8 - 1;
        f.title = (i % 3 == 0).then(|| format!("Название {}", i % 2));
        f.imported_at = gallery_types::Timestamp::from_unix_secs(1_700_000_000 + (i % 4) as i64);
        all.push(f.insert(&conn, NOW).unwrap().0);
    }
    for sort in MediaSort::ALL {
        for order in [SortOrder::Asc, SortOrder::Desc] {
            let q = MediaListQuery {
                sort: Some(*sort),
                order: Some(order),
                ..Default::default()
            };
            let reference = walk(&conn, q.clone(), 500);
            assert_eq!(reference.len(), all.len(), "{sort} {order}");
            for limit in [1, 2, 3, 7] {
                assert_eq!(
                    walk(&conn, q.clone(), limit),
                    reference,
                    "{sort} {order} {limit}"
                );
            }
        }
    }
}

#[test]
fn foreign_or_garbage_cursors_are_rejected() {
    let (conn, root) = conn();
    for i in 0..3 {
        photo(
            &conn,
            root,
            &format!("{i}.jpg"),
            Some("2024-01-01T00:00:00"),
        );
    }
    let page = query::list_media(
        &conn,
        &MediaListQuery {
            limit: Some(1),
            ..Default::default()
        },
        gallery_types::Visibility::All,
    )
    .unwrap();
    let cursor = page.next.unwrap();
    let other_sort = MediaListQuery {
        sort: Some(MediaSort::Rating),
        cursor: Some(cursor),
        ..Default::default()
    };
    assert!(matches!(
        query::list_media(&conn, &other_sort, gallery_types::Visibility::All),
        Err(Error::InvalidCursor)
    ));
    let garbage = MediaListQuery {
        cursor: Some(Cursor("not-a-cursor".into())),
        ..Default::default()
    };
    assert!(matches!(
        query::list_media(&conn, &garbage, gallery_types::Visibility::All),
        Err(Error::InvalidCursor)
    ));
}

fn tag(conn: &Connection, parent: Option<i64>, name: &str) -> TagId {
    conn.execute(
        "INSERT INTO tags (parent_id, name, name_key, created_at) VALUES (?1, ?2, ?3, 0)",
        params![parent, name, gallery_types::tags::name_key(name)],
    )
    .unwrap();
    TagId(conn.last_insert_rowid())
}

fn attach(conn: &Connection, m: MediaId, t: TagId) {
    conn.execute(
        "INSERT INTO media_tags (media_id, tag_id) VALUES (?1, ?2)",
        params![m, t],
    )
    .unwrap();
}

fn run(conn: &Connection, f: impl FnOnce(&mut MediaListQuery)) -> Vec<i64> {
    let mut q = MediaListQuery::default();
    f(&mut q);
    let mut v = list(conn, q);
    v.sort_unstable();
    v
}

fn event(conn: &Connection, name: &str) -> EventId {
    conn.execute(
        "INSERT INTO events (name, created_at, updated_at) VALUES (?1, 0, 0)",
        [name],
    )
    .unwrap();
    EventId(conn.last_insert_rowid())
}

#[test]
fn request_filters() {
    let (conn, root) = conn();
    let albums = tag(&conn, None, "Albums");
    let dacha = tag(&conn, Some(albums.0), "Дача");
    let other = tag(&conn, None, "Other");
    let ev = event(&conn, "Белые ночи");
    let roll = insert_roll(&conn, NOW, "web").unwrap();

    let mut f = MediaFixture::new(root, "a.NEF").taken("2024-05-17T12:00:00");
    f.format = MediaFormat::Raw;
    f.rating = 4;
    f.flagged = true;
    f.event = Some(ev);
    f.location = Some((59.94, 30.31));
    f.roll = Some(roll);
    let a = f.insert(&conn, NOW).unwrap();
    let mut f = MediaFixture::new(root, "b.mp4").taken("2024-05-18T12:00:00");
    f.kind = MediaKind::Video;
    f.format = MediaFormat::Mp4;
    f.rating = 2;
    f.location = Some((-33.9, 151.2));
    let b = f.insert(&conn, NOW).unwrap();
    let c = photo(&conn, root, "c.jpg", Some("2023-01-01T00:00:00"));
    attach(&conn, a, dacha);
    attach(&conn, c, other);
    conn.execute(
        "INSERT INTO places (geoname_id, name, country, lat, lon) VALUES (1, 'Saint Petersburg', 'RU', 59.9, 30.3)",
        [],
    )
    .unwrap();
    conn.execute("UPDATE media SET place_id = 1 WHERE id = ?1", [a])
        .unwrap();
    conn.execute(
        "INSERT INTO persons (name, name_key, created_at, updated_at) VALUES ('Мария', 'мария', 0, 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO faces (media_id, box_x, box_y, box_w, box_h, person_id, state, source, created_at, updated_at) \
         VALUES (?1, 0.1, 0.1, 0.2, 0.2, 1, 'confirmed', 'manual', 0, 0)",
        [b],
    )
    .unwrap();

    assert_eq!(
        run(&conn, |q| q.tag = Some(TagId(1))),
        vec![a.0],
        "descendants of Albums"
    );
    assert_eq!(run(&conn, |q| q.tag = Some(TagId(3))), vec![c.0]);
    assert_eq!(run(&conn, |q| q.event = Some(EventId(1))), vec![a.0]);
    assert_eq!(
        run(&conn, |q| q.person = Some(gallery_types::PersonId(1))),
        vec![b.0]
    );
    assert_eq!(
        run(&conn, |q| q.rating_min = Some(Rating::new(2).unwrap())),
        vec![a.0, b.0]
    );
    assert_eq!(run(&conn, |q| q.flagged = Some(true)), vec![a.0]);
    assert_eq!(run(&conn, |q| q.flagged = Some(false)), vec![b.0, c.0]);
    assert_eq!(run(&conn, |q| q.kind = Some(KindFilter::Raw)), vec![a.0]);
    assert_eq!(run(&conn, |q| q.kind = Some(KindFilter::Video)), vec![b.0]);
    assert_eq!(
        run(&conn, |q| q.kind = Some(KindFilter::Photo)),
        vec![a.0, c.0]
    );
    assert_eq!(
        run(&conn, |q| {
            q.from = Some("2024-01-01T00:00:00Z".parse().unwrap());
            q.to = Some("2024-05-18T00:00:00Z".parse().unwrap());
        }),
        vec![a.0]
    );
    assert_eq!(
        run(&conn, |q| q.bbox =
            Some("29,59,31,60".parse::<BBox>().unwrap())),
        vec![a.0]
    );
    // A point exactly on the edge is inside (the R*Tree only pre-selects; its 32-bit
    // coordinates are rounded outward).
    assert_eq!(
        run(&conn, |q| q.bbox =
            Some("30.31,59.94,30.5,60".parse::<BBox>().unwrap())),
        vec![a.0]
    );
    assert_eq!(
        run(&conn, |q| q.bbox =
            Some("30.3101,59.94,30.5,60".parse::<BBox>().unwrap())),
        Vec::<i64>::new()
    );
    // A box crossing the antimeridian (east of 150°E or west of 31°E).
    assert_eq!(
        run(&conn, |q| q.bbox =
            Some("150,-40,31,61".parse::<BBox>().unwrap())),
        vec![a.0, b.0]
    );
    assert_eq!(
        run(&conn, |q| q.place = Some(gallery_types::PlaceId(1))),
        vec![a.0]
    );
    assert_eq!(run(&conn, |q| q.roll = Some(roll)), vec![a.0]);
    conn.execute("UPDATE media SET offline = 1 WHERE id = ?1", [b])
        .unwrap();
    assert_eq!(run(&conn, |q| q.offline = Some(true)), vec![b.0]);
    assert_eq!(run(&conn, |q| q.offline = Some(false)), vec![a.0, c.0]);
    conn.execute("UPDATE media SET offline = 0 WHERE id = ?1", [b])
        .unwrap();
    // Free text: tag of an ancestor, event name, person, place, Cyrillic case folding.
    assert_eq!(run(&conn, |q| q.q = Some("albums".into())), vec![a.0]);
    assert_eq!(run(&conn, |q| q.q = Some("ДАЧА".into())), vec![a.0]);
    assert_eq!(run(&conn, |q| q.q = Some("белые НОЧИ".into())), vec![a.0]);
    assert_eq!(run(&conn, |q| q.q = Some("мари".into())), vec![b.0]);
    assert_eq!(run(&conn, |q| q.q = Some("petersburg".into())), vec![a.0]);
    assert_eq!(run(&conn, |q| q.q = Some("c.jpg".into())), vec![c.0]);
    assert_eq!(
        run(&conn, |q| q.q = Some("дача other".into())),
        Vec::<i64>::new()
    );
    assert!(matches!(
        query::list_media(
            &conn,
            &MediaListQuery {
                q: Some("x".repeat(1000)),
                ..Default::default()
            },
            gallery_types::Visibility::All
        ),
        Err(Error::Invalid { field: "q", .. })
    ));
}

#[test]
fn unicode_text_criteria() {
    let (conn, root) = conn();
    let mut f = MediaFixture::new(root, "x/ЁЛКА.jpg");
    f.title = Some("Белые ночи".into());
    f.comment = Some("Café crème".into());
    let a = f.insert(&conn, NOW).unwrap();
    let mut f = MediaFixture::new(root, "x/other.jpg");
    f.title = Some("Ночной город".into());
    let b = f.insert(&conn, NOW).unwrap();
    let c = MediaFixture::new(root, "x/plain.jpg")
        .insert(&conn, NOW)
        .unwrap();
    use TextField::*;
    use TextMode::*;
    assert_eq!(search(&conn, text(Title, Contains, "НОЧ")), vec![a.0, b.0]);
    assert_eq!(search(&conn, text(Title, StartsWith, "белые")), vec![a.0]);
    assert_eq!(search(&conn, text(Title, EndsWith, "ГОРОД")), vec![b.0]);
    assert_eq!(
        search(&conn, text(Title, IsExactly, "белые НОЧИ")),
        vec![a.0]
    );
    assert_eq!(
        search(&conn, text(Title, DoesNotContain, "ночи")),
        vec![b.0, c.0]
    );
    assert_eq!(search(&conn, text(Title, IsSet, "")), vec![a.0, b.0]);
    assert_eq!(search(&conn, text(Title, IsNotSet, "")), vec![c.0]);
    // NFD input matches NFC storage.
    assert_eq!(
        search(&conn, text(Comment, Contains, "cafe\u{301}")),
        vec![a.0]
    );
    assert_eq!(search(&conn, text(FileName, StartsWith, "ёлка")), vec![a.0]);
    assert_eq!(search(&conn, text(Any, Contains, "crème")), vec![a.0]);
    assert_eq!(search(&conn, text(Any, DoesNotContain, "ноч")), vec![c.0]);
}

#[test]
fn ast_operators_and_shotwell_criteria() {
    let (conn, root) = conn();
    let ev = event(&conn, "Лето");
    let mut f = MediaFixture::new(root, "a.jpg").taken("2024-05-17T23:59:59");
    f.rating = 5;
    f.event = Some(ev);
    f.location = Some((1.0, 2.0));
    let a = f.insert(&conn, NOW).unwrap();
    let mut f = MediaFixture::new(root, "b.jpg").taken("2024-05-18T00:00:00");
    f.rating = -1;
    let b = f.insert(&conn, NOW).unwrap();
    let c = photo(&conn, root, "c.png", None);
    conn.execute("UPDATE media SET format = 'png' WHERE id = ?1", [c])
        .unwrap();
    let t = tag(&conn, None, "T");
    attach(&conn, b, t);
    conn.execute(
        "UPDATE media SET edits_json = '{\"version\":1,\"orientation\":6}' WHERE id = ?1",
        [a],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO media_files (media_id, role, root_id, rel_path, size, format, created_at) \
         VALUES (?1, 'edited', ?2, 'c_modified.png', 1, 'png', 0)",
        params![c, root],
    )
    .unwrap();

    let d = |s: &str| Some(s.parse().unwrap());
    let rating = |cmp, v| SearchQuery::Rating {
        cmp,
        value: Rating::new(v).unwrap(),
    };
    assert_eq!(search(&conn, rating(Cmp::Gte, 1)), vec![a.0]);
    assert_eq!(search(&conn, rating(Cmp::Lte, 0)), vec![b.0, c.0]);
    assert_eq!(search(&conn, rating(Cmp::Eq, -1)), vec![b.0]);
    assert_eq!(
        search(&conn, SearchQuery::Modified { value: true }),
        vec![a.0, c.0]
    );
    assert_eq!(
        search(&conn, SearchQuery::Modified { value: false }),
        vec![b.0]
    );
    let taken = |cmp, date, until| SearchQuery::Taken { cmp, date, until };
    assert_eq!(
        search(&conn, taken(DateCmp::On, d("2024-05-17"), None)),
        vec![a.0]
    );
    assert_eq!(
        search(&conn, taken(DateCmp::After, d("2024-05-17"), None)),
        vec![b.0]
    );
    assert_eq!(
        search(&conn, taken(DateCmp::Before, d("2024-05-18"), None)),
        vec![a.0]
    );
    assert_eq!(
        search(
            &conn,
            taken(DateCmp::Between, d("2024-05-17"), d("2024-05-18"))
        ),
        vec![a.0, b.0]
    );
    assert_eq!(search(&conn, taken(DateCmp::Unset, None, None)), vec![c.0]);
    assert_eq!(search(&conn, SearchQuery::Untagged), vec![a.0, c.0]);
    assert_eq!(search(&conn, SearchQuery::NoEvent), vec![b.0, c.0]);
    assert_eq!(
        search(&conn, SearchQuery::HasLocation { value: true }),
        vec![a.0]
    );
    conn.execute("UPDATE media SET offline = 1 WHERE id = ?1", [c])
        .unwrap();
    assert_eq!(
        search(&conn, SearchQuery::Offline { value: true }),
        vec![c.0]
    );
    assert_eq!(
        search(
            &conn,
            SearchQuery::Not {
                of: Box::new(SearchQuery::Offline { value: true })
            }
        ),
        vec![a.0, b.0]
    );
    conn.execute("UPDATE media SET offline = 0 WHERE id = ?1", [c])
        .unwrap();
    assert_eq!(
        search(
            &conn,
            SearchQuery::Format {
                format: MediaFormat::Png
            }
        ),
        vec![c.0]
    );
    assert_eq!(search(&conn, SearchQuery::Event { event: ev }), vec![a.0]);
    // ANY / ALL / NONE, including NOT over criteria that are NULL for some rows.
    let any = SearchQuery::Any {
        of: vec![rating(Cmp::Eq, 5), SearchQuery::Untagged],
    };
    assert_eq!(search(&conn, any.clone()), vec![a.0, c.0]);
    let none = SearchQuery::Not { of: Box::new(any) };
    assert_eq!(search(&conn, none), vec![b.0]);
    let not_event = SearchQuery::Not {
        of: Box::new(SearchQuery::Event { event: ev }),
    };
    assert_eq!(search(&conn, not_event), vec![b.0, c.0]);
    let not_title = SearchQuery::Not {
        of: Box::new(text(TextField::EventName, TextMode::Contains, "лет")),
    };
    assert_eq!(search(&conn, not_title), vec![b.0, c.0]);
    assert_eq!(
        search(&conn, SearchQuery::Any { of: vec![] }),
        Vec::<i64>::new()
    );
    assert_eq!(
        search(&conn, SearchQuery::All { of: vec![] }),
        vec![a.0, b.0, c.0]
    );
}

#[test]
fn saved_search_parameter_uses_the_same_builder() {
    let (conn, root) = conn();
    let mut f = MediaFixture::new(root, "a.jpg");
    f.rating = 5;
    let a = f.insert(&conn, NOW).unwrap();
    photo(&conn, root, "b.jpg", None);
    let ast = SearchQuery::Rating {
        cmp: Cmp::Gte,
        value: Rating::new(4).unwrap(),
    };
    let s = searches::create(
        &conn,
        &CreateSearchRequest {
            name: "Лучшее".into(),
            query: ast.clone(),
        },
        NOW,
    )
    .unwrap();
    let via_param = list(
        &conn,
        MediaListQuery {
            search: Some(s.id),
            ..Default::default()
        },
    );
    assert_eq!(via_param, vec![a.0]);
    assert_eq!(search(&conn, ast.clone()), vec![a.0]);
    // A saved search at the depth limit still evaluates when wrapped with other filters.
    let mut deep = ast;
    for _ in 1..gallery_types::search::MAX_DEPTH {
        deep = SearchQuery::All { of: vec![deep] };
    }
    let s = searches::create(
        &conn,
        &CreateSearchRequest {
            name: "Глубокий".into(),
            query: deep,
        },
        NOW,
    )
    .unwrap();
    let wrapped = list(
        &conn,
        MediaListQuery {
            search: Some(s.id),
            q: Some("a.jpg".into()),
            ..Default::default()
        },
    );
    assert_eq!(wrapped, vec![a.0]);
    let missing = MediaListQuery {
        search: Some(gallery_types::SavedSearchId(99)),
        ..Default::default()
    };
    assert!(matches!(
        query::list_media(&conn, &missing, gallery_types::Visibility::All),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn buckets_by_month_and_day() {
    let (conn, root) = conn();
    for (i, t) in [
        "2024-05-17T10:00:00",
        "2024-05-17T11:00:00",
        "2024-05-02T00:00:00",
        "2023-12-31T23:00:00",
    ]
    .iter()
    .enumerate()
    {
        photo(&conn, root, &format!("{i}.jpg"), Some(t));
    }
    photo(&conn, root, "x.jpg", None);
    let months = query::buckets(
        &conn,
        &BucketsQuery::default(),
        gallery_types::Visibility::All,
    )
    .unwrap();
    assert_eq!(months.by, BucketBy::Month);
    let pairs: Vec<(Option<String>, u64)> = months
        .buckets
        .into_iter()
        .map(|b| (b.key, b.count))
        .collect();
    assert_eq!(
        pairs,
        vec![
            (Some("2024-05".into()), 3),
            (Some("2023-12".into()), 1),
            (None, 1)
        ]
    );
    let days = query::buckets(
        &conn,
        &BucketsQuery {
            by: Some(BucketBy::Day),
            rating_min: Some(Rating::UNRATED),
            ..Default::default()
        },
        gallery_types::Visibility::All,
    )
    .unwrap();
    assert_eq!(days.buckets[0].key.as_deref(), Some("2024-05-17"));
    assert_eq!(days.buckets[0].count, 2);
    assert_eq!(days.buckets.len(), 4);
}

#[test]
fn duplicate_groups_never_overlap() {
    use gallery_library::duplicates;
    use gallery_types::Sha256Digest;
    let (conn, root) = conn();
    let sha = |b: u8| Some(Sha256Digest::from_slice(&[b; 32]).unwrap());
    // (name, sha256, md5): a and b are the same content and hashed; c is a not yet
    // hashed copy of them (same MD5), listed with them only once it is hashed; d and e
    // are a pair known by MD5 only; f is a hashed item whose not yet hashed copy is g;
    // h and i share an MD5 but have different SHA-256 (never paired by MD5 alone).
    let rows: [(&str, Option<Sha256Digest>, [u8; 16]); 9] = [
        ("a.jpg", sha(1), [1; 16]),
        ("b.jpg", sha(1), [1; 16]),
        ("c.jpg", None, [1; 16]),
        ("d.jpg", None, [2; 16]),
        ("e.jpg", None, [2; 16]),
        ("f.jpg", sha(3), [3; 16]),
        ("g.jpg", None, [3; 16]),
        ("h.jpg", sha(4), [4; 16]),
        ("i.jpg", sha(5), [4; 16]),
    ];
    let mut id = std::collections::BTreeMap::new();
    for (name, sha256, md5) in rows {
        let mut f = MediaFixture::new(root, format!("dup/{name}"));
        f.sha256 = sha256;
        f.md5 = Some(md5);
        id.insert(name, f.insert(&conn, NOW).unwrap().get());
    }
    let mut groups = Vec::new();
    let mut cursor = None;
    loop {
        let page =
            duplicates::list(&conn, 1, cursor.as_ref(), gallery_types::Visibility::All).unwrap();
        groups.extend(page.items.into_iter().map(|g| {
            let mut m: Vec<i64> = g.media.iter().map(|s| s.id.get()).collect();
            m.sort_unstable();
            m
        }));
        match page.next {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    let ids = |names: &[&str]| names.iter().map(|n| id[n]).collect::<Vec<_>>();
    assert_eq!(
        groups,
        vec![
            ids(&["a.jpg", "b.jpg"]),
            ids(&["d.jpg", "e.jpg"]),
            ids(&["f.jpg", "g.jpg"])
        ]
    );
    let mut all: Vec<i64> = groups.concat();
    let n = all.len();
    all.sort_unstable();
    all.dedup();
    assert_eq!(all.len(), n, "an item is in at most one group");
}

#[test]
fn folders_tree_and_filter() {
    let (conn, root) = conn();
    let other_root = gallery_library::roots::ensure_root(
        &conn,
        std::path::Path::new("/other"),
        gallery_library::roots::RootKind::Library,
        NOW,
    )
    .unwrap();
    let add = |root, rel: &str| MediaFixture::new(root, rel).insert(&conn, NOW).unwrap();
    let top = add(root, "top.jpg");
    let may = add(root, "2024/05/a.jpg");
    let may_deep = add(root, "2024/05/17/b.jpg");
    let may_x = add(root, "2024/05x/c.jpg");
    let dash = add(root, "2024-05/d.jpg");
    let dot = add(root, "2024.05/e.jpg");
    let year = add(root, "2024/f.jpg");
    let summer = add(root, "Дача/Лето/g.jpg");
    let dacha = add(root, "Дача/h.jpg");
    let elsewhere = add(other_root, "2024/05/i.jpg");
    let mut f = MediaFixture::new(root, "2024/05/trashed.jpg");
    f.trashed_at = Some(NOW);
    f.insert(&conn, NOW).unwrap();
    let mut f = MediaFixture::new(root, "2024/05/hidden.jpg");
    f.hidden = true;
    let hidden = f.insert(&conn, NOW).unwrap();

    let folder = |r: gallery_types::RootId, path: &str, recursive: bool| {
        search(
            &conn,
            SearchQuery::Folder {
                root: r,
                path: path.into(),
                recursive,
            },
        )
    };
    // The range of `2024/05` does not reach its neighbours `2024/05x`, `2024-05`, `2024.05`.
    assert_eq!(folder(root, "2024/05", false), vec![may.0]);
    assert_eq!(folder(root, "2024/05", true), vec![may.0, may_deep.0]);
    assert_eq!(folder(root, "2024", false), vec![year.0]);
    assert_eq!(
        folder(root, "2024", true),
        vec![may.0, may_deep.0, may_x.0, year.0]
    );
    assert_eq!(folder(root, "2024-05", true), vec![dash.0]);
    assert_eq!(folder(root, "2024.05", false), vec![dot.0]);
    assert_eq!(folder(root, "", false), vec![top.0]);
    assert_eq!(
        folder(root, "", true),
        vec![
            top.0, may.0, may_deep.0, may_x.0, dash.0, dot.0, year.0, summer.0, dacha.0
        ]
    );
    // Cyrillic names: `substr` counts characters.
    assert_eq!(folder(root, "Дача", false), vec![dacha.0]);
    assert_eq!(folder(root, "Дача", true), vec![summer.0, dacha.0]);
    assert_eq!(folder(root, "Дача/Лето", false), vec![summer.0]);
    assert_eq!(folder(other_root, "2024/05", false), vec![elsewhere.0]);
    assert_eq!(folder(root, "2023", true), Vec::<i64>::new());

    // Request parameters.
    assert_eq!(
        run(&conn, |q| {
            q.folder_root = Some(root);
            q.folder = Some("2024/05".into());
            q.subfolders = Some(true);
        }),
        vec![may.0, may_deep.0]
    );
    assert_eq!(
        run(&conn, |q| {
            q.folder_root = Some(root);
            q.folder = Some("2024/05".into());
            q.hidden = Some(gallery_types::api::media::HiddenFilter::Include);
        }),
        vec![may.0, hidden.0]
    );
    assert_eq!(run(&conn, |q| q.folder_root = Some(root)), vec![top.0]);
    let err = |f: fn(&mut MediaListQuery)| {
        let mut q = MediaListQuery::default();
        f(&mut q);
        query::list_media(&conn, &q, gallery_types::Visibility::All).unwrap_err()
    };
    assert!(matches!(
        err(|q| q.folder = Some("2024".into())),
        Error::Invalid {
            field: "folder_root",
            ..
        }
    ));
    for bad in ["/2024", "2024/", "2024//05"] {
        let mut q = MediaListQuery {
            folder_root: Some(root),
            folder: Some(bad.into()),
            ..Default::default()
        };
        assert!(
            matches!(
                query::list_media(&conn, &q, gallery_types::Visibility::All),
                Err(Error::Invalid {
                    field: "folder",
                    ..
                })
            ),
            "{bad}"
        );
        q.folder = None;
        q.query = Some(format!(
            r#"{{"op":"folder","root":{},"path":"{bad}"}}"#,
            root.0
        ));
        assert!(
            query::list_media(&conn, &q, gallery_types::Visibility::All).is_err(),
            "{bad}"
        );
    }

    // The tree: direct and subtree counts, ancestors, one "" entry per root, pre-order.
    let tree = |q: &FoldersQuery| -> Vec<(i64, String, u64, u64)> {
        query::folders(&conn, q, gallery_types::Visibility::All)
            .unwrap()
            .folders
            .into_iter()
            .map(|e| (e.root.0, e.path, e.count, e.total))
            .collect()
    };
    let r = root.0;
    let o = other_root.0;
    let e = |root: i64, p: &str, c: u64, t: u64| (root, p.to_owned(), c, t);
    assert_eq!(
        tree(&FoldersQuery::default()),
        vec![
            e(r, "", 1, 9),
            e(r, "2024", 1, 4),
            e(r, "2024/05", 1, 2),
            e(r, "2024/05/17", 1, 1),
            e(r, "2024/05x", 1, 1),
            e(r, "2024-05", 1, 1),
            e(r, "2024.05", 1, 1),
            e(r, "Дача", 1, 2),
            e(r, "Дача/Лето", 1, 1),
            e(o, "", 0, 1),
            e(o, "2024", 0, 1),
            e(o, "2024/05", 1, 1),
        ]
    );
    // Filters apply: hidden items counted only on request, trashed ones only in the trash.
    let with_hidden = tree(&FoldersQuery {
        hidden: Some(gallery_types::api::media::HiddenFilter::Include),
        ..Default::default()
    });
    assert!(with_hidden.contains(&e(r, "2024/05", 2, 3)));
    let trash = tree(&FoldersQuery {
        trash: Some(true),
        ..Default::default()
    });
    assert_eq!(
        trash,
        vec![e(r, "", 0, 1), e(r, "2024", 0, 1), e(r, "2024/05", 1, 1)]
    );
    let within = tree(&FoldersQuery {
        folder_root: Some(root),
        folder: Some("Дача".into()),
        subfolders: Some(true),
        ..Default::default()
    });
    assert_eq!(
        within,
        vec![e(r, "", 0, 2), e(r, "Дача", 1, 2), e(r, "Дача/Лето", 1, 1)]
    );
    assert!(matches!(
        query::folders(
            &conn,
            &FoldersQuery {
                folder: Some("x".into()),
                ..Default::default()
            },
            gallery_types::Visibility::All
        ),
        Err(Error::Invalid {
            field: "folder_root",
            ..
        })
    ));
}

/// Users and devices of the origin fixtures: user 1 with phones 1 ("Pixel 8") and 2.
fn origin_devices(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO users (id, username, username_key, display_name, role, webauthn_user_id, created_at, updated_at) \
         VALUES (1, 'anna', 'anna', 'Anna', 'editor', zeroblob(16), 1, 1); \
         INSERT INTO devices (id, user_id, name, platform, public_key_jwk, jkt, scopes_json, created_at) \
         VALUES (1, 1, 'Pixel 8', 'android', '{}', 'jkt-1', '[\"sync\"]', 1), \
                (2, 1, 'iPhone', 'ios', '{}', 'jkt-2', '[\"sync\"]', 1);",
    )
    .unwrap();
}

fn set_shotwell_id(conn: &Connection, m: MediaId, shotwell_id: i64) {
    conn.execute(
        "UPDATE media SET shotwell_kind = 'photo', shotwell_id = ?1 WHERE id = ?2",
        params![shotwell_id, m.0],
    )
    .unwrap();
}

/// One item per origin rule (DESIGN.md §9.2 `origin=`).
struct OriginFixture {
    web: i64,
    cli: i64,
    reconcile: i64,
    pixel: i64,
    iphone: i64,
    shotwell_roll: i64,
    shotwell_no_roll: i64,
    adopted: i64,
    pixel_in_shotwell: i64,
    duplicate: i64,
    hidden_pixel: i64,
}

fn origin_fixture(conn: &Connection, root: gallery_types::RootId) -> OriginFixture {
    use gallery_library::testing::insert_device_roll;
    use gallery_types::{DeviceId, UserId};
    origin_devices(conn);
    let web_roll = insert_roll(conn, NOW, "web").unwrap();
    let cli_roll = insert_roll(conn, NOW, "cli").unwrap();
    let reconcile_roll = insert_roll(conn, NOW, "reconcile").unwrap();
    let shotwell_roll = insert_roll(conn, NOW, "shotwell").unwrap();
    let pixel_roll = insert_device_roll(conn, NOW, UserId(1), DeviceId(1)).unwrap();
    let iphone_roll = insert_device_roll(conn, NOW, UserId(1), DeviceId(2)).unwrap();
    let add = |name: &str, roll: Option<gallery_types::ImportRollId>| {
        let mut f = MediaFixture::new(root, name);
        f.roll = roll;
        f.insert(conn, NOW).unwrap()
    };
    let web = add("web.jpg", Some(web_roll));
    let cli = add("cli.jpg", Some(cli_roll));
    let reconcile = add("reconcile.jpg", Some(reconcile_roll));
    let pixel = add("pixel.jpg", Some(pixel_roll));
    let iphone = add("iphone.jpg", Some(iphone_roll));
    let shotwell_with_roll = add("shotwell-roll.jpg", Some(shotwell_roll));
    set_shotwell_id(conn, shotwell_with_roll, 101);
    let shotwell_no_roll = add("shotwell-no-roll.jpg", None);
    set_shotwell_id(conn, shotwell_no_roll, 102);
    // Found by reconcile first, adopted by the Shotwell import later.
    let adopted = add("adopted.jpg", Some(reconcile_roll));
    set_shotwell_id(conn, adopted, 103);
    // Uploaded by the phone, adopted by Shotwell later: the uploader wins.
    let pixel_in_shotwell = add("pixel-shotwell.jpg", Some(pixel_roll));
    set_shotwell_id(conn, pixel_in_shotwell, 104);
    let duplicate = add("duplicate.jpg", None);
    let mut f = MediaFixture::new(root, "hidden-pixel.jpg");
    f.roll = Some(pixel_roll);
    f.hidden = true;
    let hidden_pixel = f.insert(conn, NOW).unwrap();
    OriginFixture {
        web: web.0,
        cli: cli.0,
        reconcile: reconcile.0,
        pixel: pixel.0,
        iphone: iphone.0,
        shotwell_roll: shotwell_with_roll.0,
        shotwell_no_roll: shotwell_no_roll.0,
        adopted: adopted.0,
        pixel_in_shotwell: pixel_in_shotwell.0,
        duplicate: duplicate.0,
        hidden_pixel: hidden_pixel.0,
    }
}

fn sorted(mut v: Vec<i64>) -> Vec<i64> {
    v.sort_unstable();
    v
}

#[test]
fn origin_filter_classifies_every_item() {
    use gallery_types::api::media::HiddenFilter;
    use gallery_types::{DeviceId, MediaOrigin};
    let (conn, root) = conn();
    let f = origin_fixture(&conn, root);
    let by_origin = |origin: MediaOrigin| run(&conn, |q| q.origin = Some(origin));
    let expected = [
        (
            MediaOrigin::Shotwell,
            sorted(vec![f.shotwell_roll, f.shotwell_no_roll, f.adopted]),
        ),
        (
            MediaOrigin::Device,
            sorted(vec![f.pixel, f.iphone, f.pixel_in_shotwell]),
        ),
        (MediaOrigin::Web, vec![f.web]),
        (MediaOrigin::Cli, vec![f.cli]),
        (MediaOrigin::Reconcile, vec![f.reconcile]),
        (MediaOrigin::Other, vec![f.duplicate]),
    ];
    assert_eq!(expected.len(), MediaOrigin::ALL.len());
    // The six sets partition every visible item.
    let all = run(&conn, |_| {});
    let mut union = Vec::new();
    for (origin, want) in &expected {
        assert_eq!(&by_origin(*origin), want, "{origin:?}");
        union.extend(want.iter().copied());
        // `Not` has no NULL leak: the complement is everything else.
        let not = search(
            &conn,
            SearchQuery::Not {
                of: Box::new(SearchQuery::Origin {
                    origin: *origin,
                    device: None,
                }),
            },
        );
        let rest: Vec<i64> = all
            .iter()
            .copied()
            .filter(|id| !want.contains(id))
            .collect();
        assert_eq!(not, rest, "not {origin:?}");
    }
    assert_eq!(sorted(union), all, "the origins partition the listing");
    assert!(!all.contains(&f.hidden_pixel));

    // `origin_device` narrows to one phone and implies `origin=device`.
    let pixel = run(&conn, |q| q.origin_device = Some(DeviceId(1)));
    assert_eq!(pixel, sorted(vec![f.pixel, f.pixel_in_shotwell]));
    assert_eq!(
        run(&conn, |q| {
            q.origin = Some(MediaOrigin::Device);
            q.origin_device = Some(DeviceId(2));
        }),
        vec![f.iphone]
    );
    // An unknown device lists nothing (no oracle).
    assert!(run(&conn, |q| q.origin_device = Some(DeviceId(999))).is_empty());
    // Hidden items stay out unless asked for.
    assert_eq!(
        run(&conn, |q| {
            q.origin_device = Some(DeviceId(1));
            q.hidden = Some(HiddenFilter::Include);
        }),
        sorted(vec![f.pixel, f.pixel_in_shotwell, f.hidden_pixel])
    );
    // A device with another origin is refused.
    let bad = query::list_media(
        &conn,
        &MediaListQuery {
            origin: Some(MediaOrigin::Web),
            origin_device: Some(DeviceId(1)),
            ..MediaListQuery::default()
        },
        gallery_types::Visibility::All,
    );
    assert!(
        matches!(
            bad,
            Err(Error::Invalid {
                field: "origin_device",
                ..
            })
        ),
        "{bad:?}"
    );
    // A device inside a saved-search AST with another origin is refused too.
    let bad_ast = query::list(
        &conn,
        &MediaFilter::search(SearchQuery::Origin {
            origin: MediaOrigin::Cli,
            device: Some(DeviceId(1)),
        }),
        MediaSort::Taken,
        SortOrder::Asc,
        10,
        None,
    );
    assert!(matches!(bad_ast, Err(Error::Invalid { .. })), "{bad_ast:?}");

    // A revoked phone still matches its uploads.
    conn.execute("UPDATE devices SET revoked_at = 1 WHERE id = 2", [])
        .unwrap();
    assert_eq!(
        run(&conn, |q| q.origin_device = Some(DeviceId(2))),
        vec![f.iphone]
    );
    // Deleting the user removes the phones: the uploads stay `device`, with no device.
    conn.execute("DELETE FROM users WHERE id = 1", []).unwrap();
    assert_eq!(
        by_origin(MediaOrigin::Device),
        sorted(vec![f.pixel, f.iphone, f.pixel_in_shotwell])
    );
    assert!(run(&conn, |q| q.origin_device = Some(DeviceId(1))).is_empty());
}

#[test]
fn origin_facet_counts_match_the_filters() {
    use gallery_types::api::media::{HiddenFilter, OriginsQuery};
    use gallery_types::{DeviceId, MediaOrigin, Visibility};
    let (conn, root) = conn();
    origin_fixture(&conn, root);
    let facet = |q: OriginsQuery| query::origins(&conn, &q, Visibility::All).unwrap().origins;
    let rows = facet(OriginsQuery::default());
    let keys: Vec<(MediaOrigin, Option<DeviceId>, u64)> = rows
        .iter()
        .map(|r| (r.origin, r.device.as_ref().map(|d| d.id), r.count))
        .collect();
    assert_eq!(
        keys,
        [
            (MediaOrigin::Shotwell, None, 3),
            (MediaOrigin::Device, Some(DeviceId(1)), 2),
            (MediaOrigin::Device, Some(DeviceId(2)), 1),
            (MediaOrigin::Web, None, 1),
            (MediaOrigin::Cli, None, 1),
            (MediaOrigin::Reconcile, None, 1),
            (MediaOrigin::Other, None, 1),
        ]
    );
    assert_eq!(rows[1].device.as_ref().unwrap().name, "Pixel 8");
    assert!(!rows[1].device.as_ref().unwrap().revoked);
    // Each row's count is its filter's result size.
    for r in &rows {
        let listed = run(&conn, |q| {
            q.origin = Some(r.origin);
            q.origin_device = r.device.as_ref().map(|d| d.id);
        });
        assert_eq!(listed.len() as u64, r.count, "{r:?}");
    }
    // Filters apply; the hidden upload counts only when asked for.
    let only_hidden = facet(OriginsQuery {
        hidden: Some(HiddenFilter::Only),
        ..OriginsQuery::default()
    });
    assert_eq!(only_hidden.len(), 1);
    assert_eq!(
        (only_hidden[0].origin, only_hidden[0].count),
        (MediaOrigin::Device, 1)
    );
    let narrowed = facet(OriginsQuery {
        origin_device: Some(DeviceId(2)),
        ..OriginsQuery::default()
    });
    assert_eq!(narrowed.len(), 1);
    assert_eq!(narrowed[0].count, 1);
    // A revoked phone keeps its name and is marked; a deleted owner's phones collapse
    // into one row without a device.
    conn.execute("UPDATE devices SET revoked_at = 1 WHERE id = 2", [])
        .unwrap();
    let rows = facet(OriginsQuery::default());
    assert!(rows[2].device.as_ref().unwrap().revoked);
    conn.execute("DELETE FROM users WHERE id = 1", []).unwrap();
    let rows = facet(OriginsQuery::default());
    let device_rows: Vec<_> = rows
        .iter()
        .filter(|r| r.origin == MediaOrigin::Device)
        .collect();
    assert_eq!(device_rows.len(), 1);
    assert_eq!(
        (device_rows[0].device.as_ref(), device_rows[0].count),
        (None, 3)
    );
}
