//! Events and the tag tree: operations, automatic assignment and invariants (property
//! tests over random operation sequences).

mod common;

use std::collections::BTreeSet;

use common::*;
use gallery_db::rusqlite::Connection;
use gallery_library::events;
use gallery_library::settings::{EventMode, EventRules};
use gallery_library::tags::{self, TagTree};
use gallery_library::testing::MediaFixture;
use gallery_library::{Error, media};
use gallery_types::api::common::Cursor;
use gallery_types::api::events::UpdateEventRequest;
use gallery_types::api::media::SortOrder;
use gallery_types::api::tags::{CreateTagRequest, UpdateTagRequest};
use gallery_types::tags::name_key;
use gallery_types::{EventId, MediaId, TagId};
use proptest::prelude::*;

fn create_path(conn: &Connection, path: &str) -> (TagId, bool) {
    let (info, created) = tags::create(
        conn,
        &CreateTagRequest {
            path: Some(path.into()),
            ..Default::default()
        },
        NOW,
    )
    .unwrap();
    (info.id, created)
}

#[test]
fn merging_tags_respects_the_depth_limit() {
    let (conn, _) = conn();
    let chain = |prefix: &str, n: usize| {
        (0..n)
            .map(|i| format!("{prefix}{i}"))
            .collect::<Vec<_>>()
            .join("/")
    };
    let (deep, _) = create_path(&conn, &chain("a", 40));
    let (b_leaf, _) = create_path(&conn, &chain("b", 40));
    let b_root = TagTree::load(&conn).unwrap().lineage(b_leaf).unwrap()[0];
    assert!(matches!(
        tags::merge(&conn, &[b_root], deep, NOW),
        Err(Error::Invalid { field: "into", .. })
    ));
    // A shallow source fits.
    let (c1, _) = create_path(&conn, "c/c1");
    let c = TagTree::load(&conn).unwrap().lineage(c1).unwrap()[0];
    let merged = tags::merge(&conn, &[c], deep, NOW).unwrap();
    assert_eq!(merged.id, deep);
    let tree = TagTree::load(&conn).unwrap();
    assert!(tree.get(c).is_none());
    assert_eq!(tree.height(deep), 2);
}

#[test]
fn tag_paths_names_and_uniqueness() {
    let (conn, _) = conn();
    let (dacha, created) = create_path(&conn, "Albums/Дача");
    assert!(created);
    let (again, created) = create_path(&conn, "/albums/ДАЧА/");
    assert_eq!((again, created), (dacha, false));
    let info = tags::get(&conn, dacha).unwrap();
    assert_eq!(info.path, "Albums/Дача");
    let albums = info.parent_id.unwrap();
    let by_name = tags::create(
        &conn,
        &CreateTagRequest {
            name: Some("Лето".into()),
            parent_id: Some(albums),
            path: None,
        },
        NOW,
    )
    .unwrap();
    assert!(by_name.1);
    assert!(matches!(
        tags::create(
            &conn,
            &CreateTagRequest {
                name: Some("x/y".into()),
                ..Default::default()
            },
            NOW
        ),
        Err(Error::Invalid { .. })
    ));
    assert!(matches!(
        tags::create(
            &conn,
            &CreateTagRequest {
                name: Some("x".into()),
                parent_id: Some(TagId(99)),
                path: None
            },
            NOW
        ),
        Err(Error::Invalid {
            field: "parent_id",
            ..
        })
    ));
    // Rename onto a sibling's name (any case) is refused.
    assert!(matches!(
        tags::update(
            &conn,
            by_name.0.id,
            &UpdateTagRequest {
                name: Some("ДАЧА".into()),
                parent_id: None
            },
            NOW
        ),
        Err(Error::AlreadyExists(_))
    ));
    // Moving a tag below its own descendant is refused; to the root is fine.
    assert!(matches!(
        tags::update(
            &conn,
            albums,
            &UpdateTagRequest {
                name: None,
                parent_id: Some(Some(dacha))
            },
            NOW
        ),
        Err(Error::Invalid {
            field: "parent_id",
            ..
        })
    ));
    let moved = tags::update(
        &conn,
        dacha,
        &UpdateTagRequest {
            name: Some("Дача в Репино".into()),
            parent_id: Some(None),
        },
        NOW,
    )
    .unwrap();
    assert_eq!(
        (moved.parent_id, moved.path.as_str()),
        (None, "Дача в Репино")
    );
    let all = tags::list(&conn).unwrap();
    let paths: Vec<&str> = all.iter().map(|t| t.path.as_str()).collect();
    assert_eq!(paths, ["Albums", "Albums/Лето", "Дача в Репино"]);
}

#[test]
fn merging_into_the_parent_keeps_a_same_named_child() {
    let (conn, root) = conn();
    let (inner, _) = create_path(&conn, "Trips/Italy/Italy");
    let (rome, _) = create_path(&conn, "Trips/Italy/Italy/Rome");
    let tree = TagTree::load(&conn).unwrap();
    let lineage = tree.lineage(inner).unwrap();
    let (trips, italy) = (lineage[0], lineage[1]);
    let m = photo(&conn, root, "a.jpg", None);
    let n = photo(&conn, root, "b.jpg", None);
    tags::set_attached(
        &conn,
        &[inner],
        &[m],
        true,
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    tags::set_attached(
        &conn,
        &[italy],
        &[n],
        true,
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    tags::merge(&conn, &[italy], trips, NOW).unwrap();
    let tree = TagTree::load(&conn).unwrap();
    assert!(tree.get(italy).is_none());
    assert_eq!(tree.path(inner).as_deref(), Some("Trips/Italy"));
    assert_eq!(tree.path(rome).as_deref(), Some("Trips/Italy/Rome"));
    let attached = |t: TagId| -> Vec<i64> {
        let mut stmt = conn
            .prepare("SELECT media_id FROM media_tags WHERE tag_id = ?1 ORDER BY media_id")
            .unwrap();
        stmt.query_map([t], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(attached(inner), vec![m.0]);
    assert_eq!(attached(trips), vec![n.0]);
    assert_eq!(tags::get(&conn, trips).unwrap().total_count, 2);
}

#[test]
fn tag_counts_attach_detach_delete_and_merge() {
    let (conn, root) = conn();
    let (a, _) = create_path(&conn, "A");
    let (ab, _) = create_path(&conn, "A/B");
    let (c, _) = create_path(&conn, "C");
    let (cb, _) = create_path(&conn, "C/b");
    let (cbx, _) = create_path(&conn, "C/b/x");
    let m1 = photo(&conn, root, "1.jpg", None);
    let m2 = photo(&conn, root, "2.jpg", None);
    let mut t = MediaFixture::new(root, "3.jpg");
    t.trashed_at = Some(NOW);
    let m3 = t.insert(&conn, NOW).unwrap();

    let (changed, missing) = tags::attach_one(
        &conn,
        ab,
        &[m1, m2, m3, MediaId(99)],
        true,
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    assert_eq!((changed, missing), (vec![m1, m2, m3], vec![MediaId(99)]));
    tags::attach_one(&conn, a, &[m1], true, gallery_types::Visibility::All, NOW).unwrap();
    let info = tags::get(&conn, a).unwrap();
    assert_eq!(
        (info.media_count, info.total_count),
        (1, 2),
        "trashed excluded, m1 once"
    );
    let (changed, _) =
        tags::attach_one(&conn, ab, &[m2], false, gallery_types::Visibility::All, NOW).unwrap();
    assert_eq!(changed, vec![m2]);
    assert!(matches!(
        tags::attach_one(
            &conn,
            TagId(99),
            &[m1],
            true,
            gallery_types::Visibility::All,
            NOW
        ),
        Err(Error::NotFound(_))
    ));

    // Merge A into C: A/B lands next to C/b (same key) and merges into it.
    tags::attach_one(&conn, cbx, &[m2], true, gallery_types::Visibility::All, NOW).unwrap();
    let merged = tags::merge(&conn, &[a], c, NOW).unwrap();
    assert_eq!(merged.id, c);
    let tree = TagTree::load(&conn).unwrap();
    assert!(tree.get(a).is_none() && tree.get(ab).is_none());
    assert_eq!(tree.path(cbx).as_deref(), Some("C/b/x"));
    let c_info = tags::get(&conn, c).unwrap();
    assert_eq!((c_info.media_count, c_info.total_count), (1, 2));
    assert_eq!(tags::get(&conn, cb).unwrap().media_count, 1, "m1 from A/B");
    assert!(matches!(
        tags::merge(&conn, &[c], cbx, NOW),
        Err(Error::Invalid { field: "into", .. })
    ));

    let seq = last_seq(&conn);
    tags::delete(&conn, c, NOW).unwrap();
    assert!(TagTree::load(&conn).unwrap().is_empty());
    let ch = changes_after(&conn, seq);
    for t in [c, cb, cbx] {
        assert!(ch.contains(&("tag".into(), t.0, "delete".into())));
    }
    assert!(ch.contains(&("media".into(), m1.0, "update".into())));
    let left: i64 = conn
        .query_row("SELECT count(*) FROM media_tags", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
}

#[test]
fn event_list_order() {
    let (conn, root) = conn();
    let a = photo(&conn, root, "a.jpg", Some("2024-05-17T10:00:00"));
    let b = photo(&conn, root, "b.jpg", Some("2023-01-01T00:00:00"));
    let e_new = events::create(
        &conn,
        Some("new"),
        None,
        &[a],
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    let e_old = events::create(
        &conn,
        Some("old"),
        None,
        &[b],
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    let u1 = events::create(
        &conn,
        Some("u1"),
        None,
        &[],
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    let u2 = events::create(
        &conn,
        Some("u2"),
        None,
        &[],
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    let all = |order| -> Vec<EventId> {
        events::list(&conn, None, order, 10, None)
            .unwrap()
            .items
            .iter()
            .map(|e| e.id)
            .collect()
    };
    let paged = |order| -> Vec<EventId> {
        let mut out = Vec::new();
        let mut cursor = None;
        loop {
            let p = events::list(&conn, None, order, 1, cursor.as_ref()).unwrap();
            out.extend(p.items.iter().map(|e| e.id));
            match p.next {
                Some(n) => cursor = Some(n),
                None => return out,
            }
        }
    };
    // Undated events last in both directions.
    assert_eq!(all(SortOrder::Desc), vec![e_new, e_old, u2, u1]);
    assert_eq!(all(SortOrder::Asc), vec![e_old, e_new, u1, u2]);
    // Paging one by one crosses from the dated phase into the undated one.
    assert_eq!(paged(SortOrder::Desc), all(SortOrder::Desc));
    assert_eq!(paged(SortOrder::Asc), all(SortOrder::Asc));

    // A cursor of one direction is rejected by the other.
    let asc = events::list(&conn, None, SortOrder::Asc, 1, None).unwrap();
    let desc = events::list(&conn, None, SortOrder::Desc, 1, None).unwrap();
    assert!(matches!(
        events::list(&conn, None, SortOrder::Desc, 1, asc.next.as_ref()),
        Err(Error::InvalidCursor)
    ));
    assert!(matches!(
        events::list(&conn, None, SortOrder::Asc, 1, desc.next.as_ref()),
        Err(Error::InvalidCursor)
    ));
    // Cursors issued before `order` existed carry no direction and mean descending.
    let start = events::get(&conn, e_new).unwrap().start.unwrap();
    let legacy = Cursor::encode(&serde_json::json!({"k": start.as_unix_ms(), "id": e_new.0}));
    let p = events::list(&conn, None, SortOrder::Desc, 10, Some(&legacy)).unwrap();
    assert_eq!(
        p.items.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![e_old, u2, u1]
    );
    assert!(matches!(
        events::list(&conn, None, SortOrder::Asc, 10, Some(&legacy)),
        Err(Error::InvalidCursor)
    ));
}

#[test]
fn event_operations() {
    let (conn, root) = conn();
    let a = photo(&conn, root, "a.jpg", Some("2024-05-17T10:00:00"));
    let b = photo(&conn, root, "b.jpg", Some("2024-05-17T11:00:00"));
    let c = photo(&conn, root, "c.jpg", Some("2023-01-01T00:00:00"));
    let d = photo(&conn, root, "d.jpg", None);

    let e1 = events::create(
        &conn,
        Some(" Белые ночи "),
        None,
        &[a, b],
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    let e2 = events::create(
        &conn,
        None,
        Some("c"),
        &[c],
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    let empty = events::create(
        &conn,
        Some("Пусто"),
        None,
        &[],
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    let info = events::get(&conn, e1).unwrap();
    assert_eq!(info.name.as_deref(), Some("Белые ночи"));
    assert_eq!(info.media_count, 2);
    assert_eq!(
        info.primary_media_id,
        Some(a),
        "cover falls back to the first item"
    );
    assert!(!info.auto);

    // Newest first, events without dated media last; name filter is case-insensitive.
    let page = events::list(&conn, None, SortOrder::Desc, 10, None).unwrap();
    let order: Vec<EventId> = page.items.iter().map(|e| e.id).collect();
    assert_eq!(order, vec![e1, e2, empty]);
    let p1 = events::list(&conn, None, SortOrder::Desc, 2, None).unwrap();
    let p2 = events::list(&conn, None, SortOrder::Desc, 2, p1.next.as_ref()).unwrap();
    assert_eq!(
        p2.items.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![empty]
    );
    assert!(p2.next.is_none());
    let found = events::list(&conn, Some("НОЧИ"), SortOrder::Desc, 10, None).unwrap();
    assert_eq!(found.items.len(), 1);

    // Moving the only member out deletes the event.
    let seq = last_seq(&conn);
    events::move_media(&conn, &[c], Some(e1), gallery_types::Visibility::All, NOW).unwrap();
    assert!(matches!(events::get(&conn, e2), Err(Error::NotFound(_))));
    assert!(changes_after(&conn, seq).contains(&("event".into(), e2.0, "delete".into())));

    events::set_primary(&conn, e1, b, gallery_types::Visibility::All, NOW).unwrap();
    assert!(matches!(
        events::set_primary(&conn, e1, d, gallery_types::Visibility::All, NOW),
        Err(Error::Invalid {
            field: "media_id",
            ..
        })
    ));
    // Splitting the primary out clears it.
    let e3 = events::split(
        &conn,
        e1,
        &[b],
        Some("Вечер"),
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    assert_eq!(events::get(&conn, e3).unwrap().media_count, 1);
    assert_eq!(events::get(&conn, e1).unwrap().primary_media_id, Some(c));
    assert!(matches!(
        events::split(&conn, e1, &[d], None, gallery_types::Visibility::All, NOW),
        Err(Error::Invalid { field: "media", .. })
    ));

    events::update(
        &conn,
        e3,
        &UpdateEventRequest {
            name: Some(None),
            comment: Some(Some("комментарий".into())),
        },
        NOW,
    )
    .unwrap();
    let info = events::get(&conn, e3).unwrap();
    assert_eq!(
        (info.name, info.comment.as_deref()),
        (None, Some("комментарий"))
    );

    events::merge(&conn, &[e1, e3, empty], e1, NOW).unwrap();
    assert_eq!(events::get(&conn, e1).unwrap().media_count, 3);
    assert!(events::get(&conn, empty).is_err() && events::get(&conn, e3).is_err());
    assert!(matches!(
        events::merge(&conn, &[EventId(77)], e1, NOW),
        Err(Error::Invalid {
            field: "events",
            ..
        })
    ));

    // Trashed members do not count but keep the event alive.
    media::trash(&conn, &[a], gallery_types::Visibility::All, NOW).unwrap();
    assert_eq!(events::get(&conn, e1).unwrap().media_count, 2);

    events::delete(&conn, e1, NOW).unwrap();
    assert_eq!(media::detail(&conn, a).unwrap().summary.event_id, None);
}

#[test]
fn automatic_events_join_any_auto_event_of_the_day() {
    let (conn, root) = conn();
    let rules = EventRules::default();
    let late = photo(&conn, root, "1.jpg", Some("2024-05-17T23:00:00"));
    let after_midnight = photo(&conn, root, "2.jpg", Some("2024-05-18T03:59:00"));
    let morning = photo(&conn, root, "3.jpg", Some("2024-05-18T04:00:00"));
    let undated = photo(&conn, root, "4.jpg", None);
    let e1 = events::assign_auto_event(&conn, late, &rules, NOW)
        .unwrap()
        .unwrap();
    assert_eq!(
        events::assign_auto_event(&conn, after_midnight, &rules, NOW).unwrap(),
        Some(e1),
        "before 04:00 belongs to the previous day"
    );
    let e2 = events::assign_auto_event(&conn, morning, &rules, NOW)
        .unwrap()
        .unwrap();
    assert_ne!(e1, e2);
    assert!(events::get(&conn, e2).unwrap().auto);
    assert_eq!(
        events::assign_auto_event(&conn, undated, &rules, NOW).unwrap(),
        None
    );
    // A manual event of the same day is not joined.
    let manual_day = photo(&conn, root, "5.jpg", Some("2024-06-01T12:00:00"));
    let manual = events::create(
        &conn,
        Some("m"),
        None,
        &[manual_day],
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    let same_day = photo(&conn, root, "6.jpg", Some("2024-06-01T13:00:00"));
    let auto = events::assign_auto_event(&conn, same_day, &rules, NOW)
        .unwrap()
        .unwrap();
    assert_ne!(auto, manual);
    // Already assigned items keep their event.
    assert_eq!(
        events::assign_auto_event(&conn, manual_day, &rules, NOW).unwrap(),
        Some(manual)
    );
}

#[test]
fn smart_events_split_on_gaps_and_distance() {
    let (conn, root) = conn();
    let rules = EventRules {
        mode: EventMode::Smart,
        smart_gap_ms: 2 * 3_600_000,
        smart_distance_km: 30.0,
    };
    let at = |name: &str, t: &str, loc: Option<(f64, f64)>| {
        let mut f = MediaFixture::new(root, format!("s/{name}"));
        f = f.taken(t);
        f.location = loc;
        f.insert(&conn, NOW).unwrap()
    };
    let spb = Some((59.94, 30.31));
    let a = at("a", "2024-05-17T08:00:00", spb);
    let b = at("b", "2024-05-17T09:30:00", spb);
    let gap = at("c", "2024-05-17T14:00:00", spb);
    let far = at("d", "2024-05-17T14:30:00", Some((55.75, 37.62)));
    let e = |m| {
        events::assign_auto_event(&conn, m, &rules, NOW)
            .unwrap()
            .unwrap()
    };
    let ea = e(a);
    assert_eq!(e(b), ea);
    let ec = e(gap);
    assert_ne!(ec, ea, "time gap above the limit");
    let ed = e(far);
    assert!(ed != ea && ed != ec, "location jump above the limit");
}

// --- property tests ---

#[derive(Debug, Clone)]
enum TagOp {
    Create(usize, usize),
    Rename(usize, usize),
    Reparent(usize, Option<usize>),
    Merge(usize, usize),
    Delete(usize),
    Attach(usize, usize),
}

const NAMES: [&str; 6] = ["Дача", "ДАЧА", "лето", "Лето", "x", "Ёлка"];

fn tag_op() -> impl Strategy<Value = TagOp> {
    prop_oneof![
        3 => (0..8usize, 0..NAMES.len()).prop_map(|(p, n)| TagOp::Create(p, n)),
        1 => (0..8usize, 0..NAMES.len()).prop_map(|(t, n)| TagOp::Rename(t, n)),
        2 => (0..8usize, proptest::option::of(0..8usize)).prop_map(|(t, p)| TagOp::Reparent(t, p)),
        1 => (0..8usize, 0..8usize).prop_map(|(a, b)| TagOp::Merge(a, b)),
        1 => (0..8usize).prop_map(TagOp::Delete),
        2 => (0..8usize, 0..4usize).prop_map(|(t, m)| TagOp::Attach(t, m)),
    ]
}

fn tag_ids(conn: &Connection) -> Vec<TagId> {
    let mut stmt = conn.prepare("SELECT id FROM tags ORDER BY id").unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn check_tag_invariants(conn: &Connection) {
    let tree = TagTree::load(conn).unwrap();
    let mut keys = BTreeSet::new();
    for id in tag_ids(conn) {
        let n = tree.get(id).unwrap();
        // Every chain reaches a root (no cycles, no dangling parents).
        let lineage = tree.lineage(id).expect("acyclic, parents exist");
        assert_eq!(lineage.last(), Some(&id));
        assert_eq!(n.key, name_key(&n.name));
        assert!(
            keys.insert((n.parent, n.key.clone())),
            "duplicate name under a parent"
        );
        let info = tags::get(conn, id).unwrap();
        assert!(info.total_count >= info.media_count);
    }
    let dangling: i64 = conn
        .query_row(
            "SELECT count(*) FROM media_tags WHERE tag_id NOT IN (SELECT id FROM tags)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dangling, 0);
    assert_eq!(tags::list(conn).unwrap().len(), tree.len());
}

fn apply_tag_op(conn: &Connection, media: &[MediaId], op: &TagOp) {
    let ids = tag_ids(conn);
    let pick = |i: usize| ids.get(i % ids.len().max(1)).copied();
    let tx = conn.unchecked_transaction().unwrap();
    let result: Result<(), Error> = match op {
        TagOp::Create(p, n) => tags::create(
            &tx,
            &CreateTagRequest {
                name: Some(NAMES[*n].into()),
                parent_id: if *p % 3 == 0 { None } else { pick(*p) },
                path: None,
            },
            NOW,
        )
        .map(|_| ()),
        TagOp::Rename(t, n) => match pick(*t) {
            Some(t) => tags::update(
                &tx,
                t,
                &UpdateTagRequest {
                    name: Some(NAMES[*n].into()),
                    parent_id: None,
                },
                NOW,
            )
            .map(|_| ()),
            None => Ok(()),
        },
        TagOp::Reparent(t, p) => match pick(*t) {
            Some(t) => tags::update(
                &tx,
                t,
                &UpdateTagRequest {
                    name: None,
                    parent_id: Some(p.and_then(pick)),
                },
                NOW,
            )
            .map(|_| ()),
            None => Ok(()),
        },
        TagOp::Merge(a, b) => match (pick(*a), pick(*b)) {
            (Some(a), Some(b)) => tags::merge(&tx, &[a], b, NOW).map(|_| ()),
            _ => Ok(()),
        },
        TagOp::Delete(t) => pick(*t).map_or(Ok(()), |t| tags::delete(&tx, t, NOW)),
        TagOp::Attach(t, m) => match pick(*t) {
            Some(t) => tags::attach_one(
                &tx,
                t,
                &[media[*m]],
                true,
                gallery_types::Visibility::All,
                NOW,
            )
            .map(|_| ()),
            None => Ok(()),
        },
    };
    match result {
        Ok(()) => tx.commit().unwrap(),
        Err(Error::Invalid { .. } | Error::AlreadyExists(_) | Error::NotFound(_)) => {}
        Err(e) => panic!("{op:?}: {e}"),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn tag_tree_invariants_hold(ops in proptest::collection::vec(tag_op(), 1..40)) {
        let (conn, root) = conn();
        let media: Vec<MediaId> = (0..4).map(|i| photo(&conn, root, &format!("{i}.jpg"), None)).collect();
        for op in &ops {
            apply_tag_op(&conn, &media, op);
            check_tag_invariants(&conn);
        }
    }
}

#[derive(Debug, Clone)]
enum EventOp {
    Create(Vec<usize>),
    Move(Vec<usize>, Option<usize>),
    Merge(Vec<usize>, usize),
    Split(usize, Vec<usize>),
    Primary(usize, usize),
    Delete(usize),
    Auto(usize),
    Remove(usize),
}

const MEDIA: usize = 8;

fn sel() -> impl Strategy<Value = Vec<usize>> {
    proptest::collection::vec(0..MEDIA, 0..4)
}

fn event_op() -> impl Strategy<Value = EventOp> {
    prop_oneof![
        2 => sel().prop_map(EventOp::Create),
        2 => (sel(), proptest::option::of(0..6usize)).prop_map(|(s, e)| EventOp::Move(s, e)),
        1 => (proptest::collection::vec(0..6usize, 0..3), 0..6usize).prop_map(|(s, e)| EventOp::Merge(s, e)),
        1 => (0..6usize, sel()).prop_map(|(e, s)| EventOp::Split(e, s)),
        1 => (0..6usize, 0..MEDIA).prop_map(|(e, m)| EventOp::Primary(e, m)),
        1 => (0..6usize).prop_map(EventOp::Delete),
        2 => (0..MEDIA).prop_map(EventOp::Auto),
        1 => (0..MEDIA).prop_map(EventOp::Remove),
    ]
}

fn event_ids(conn: &Connection) -> Vec<EventId> {
    let mut stmt = conn.prepare("SELECT id FROM events ORDER BY id").unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn media_ids(conn: &Connection) -> Vec<MediaId> {
    let mut stmt = conn.prepare("SELECT id FROM media ORDER BY id").unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn check_event_invariants(conn: &Connection, created_empty: &BTreeSet<EventId>) {
    for e in event_ids(conn) {
        let (members, auto, primary): (i64, bool, Option<MediaId>) = conn
            .query_row(
                "SELECT (SELECT count(*) FROM media WHERE event_id = e.id), auto, primary_media_id \
                 FROM events e WHERE id = ?1",
                [e],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        if members == 0 {
            assert!(!auto, "automatic event {e} is empty");
            assert!(
                created_empty.contains(&e),
                "event {e} became empty but survived"
            );
        }
        if let Some(p) = primary {
            let ev: Option<EventId> = conn
                .query_row("SELECT event_id FROM media WHERE id = ?1", [p], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(ev, Some(e), "primary of {e} is not a member");
        }
    }
}

fn apply_event_op(conn: &Connection, op: &EventOp, created_empty: &mut BTreeSet<EventId>) {
    let evs = event_ids(conn);
    let ms = media_ids(conn);
    let ev = |i: usize| evs.get(i % evs.len().max(1)).copied();
    let m = |i: usize| ms.get(i % ms.len().max(1)).copied();
    let pick = |s: &[usize]| s.iter().filter_map(|i| m(*i)).collect::<Vec<_>>();
    let rules = EventRules::default();
    let tx = conn.unchecked_transaction().unwrap();
    let result: Result<(), Error> = match op {
        EventOp::Create(s) => events::create(
            &tx,
            None,
            None,
            &pick(s),
            gallery_types::Visibility::All,
            NOW,
        )
        .map(|id| {
            // Classify by the media the selection resolves to, not by the raw indices:
            // once every item has been removed, a non-empty selection picks nothing and
            // `create` legitimately makes an empty event.
            if pick(s).is_empty() {
                created_empty.insert(id);
            }
        }),
        EventOp::Move(s, e) => events::move_media(
            &tx,
            &pick(s),
            e.and_then(ev),
            gallery_types::Visibility::All,
            NOW,
        )
        .map(|_| ()),
        EventOp::Merge(s, into) => match ev(*into) {
            Some(into) => {
                let list: Vec<EventId> = s.iter().filter_map(|i| ev(*i)).collect();
                events::merge(&tx, &list, into, NOW)
            }
            None => Ok(()),
        },
        EventOp::Split(e, s) => match ev(*e) {
            Some(e) => events::split(&tx, e, &pick(s), None, gallery_types::Visibility::All, NOW)
                .map(|_| ()),
            None => Ok(()),
        },
        EventOp::Primary(e, mi) => match (ev(*e), m(*mi)) {
            (Some(e), Some(mi)) => {
                events::set_primary(&tx, e, mi, gallery_types::Visibility::All, NOW)
            }
            _ => Ok(()),
        },
        EventOp::Delete(e) => ev(*e).map_or(Ok(()), |e| events::delete(&tx, e, NOW)),
        EventOp::Auto(mi) => match m(*mi) {
            Some(mi) => events::assign_auto_event(&tx, mi, &rules, NOW).map(|_| ()),
            None => Ok(()),
        },
        EventOp::Remove(mi) => match m(*mi) {
            Some(mi) => media::delete_rows(&tx, &[mi], false, gallery_types::Visibility::All, NOW)
                .map(|_| ()),
            None => Ok(()),
        },
    };
    match result {
        Ok(()) => tx.commit().unwrap(),
        Err(Error::Invalid { .. } | Error::NotFound(_)) => {}
        Err(e) => panic!("{op:?}: {e}"),
    }
    // `created_empty` tracks events that have never had a member.
    let nonempty: Vec<EventId> = created_empty
        .iter()
        .copied()
        .filter(|e| {
            conn.query_row("SELECT count(*) FROM media WHERE event_id = ?1", [e], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
                > 0
        })
        .collect();
    for e in nonempty {
        created_empty.remove(&e);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn event_invariants_hold(ops in proptest::collection::vec(event_op(), 1..40)) {
        let (conn, root) = conn();
        for i in 0..MEDIA {
            let day = 1 + i % 3;
            photo(&conn, root, &format!("{i}.jpg"), Some(&format!("2024-05-{day:02}T1{i}:00:00")));
        }
        let mut created_empty = BTreeSet::new();
        for op in &ops {
            apply_event_op(&conn, op, &mut created_empty);
            check_event_invariants(&conn, &created_empty);
        }
    }
}
