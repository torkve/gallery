//! Media mutations: every one changes exactly what it says and feeds the change log.

mod common;

use std::sync::Arc;

use common::*;
use gallery_db::rusqlite::{Connection, params};
use gallery_library::derivatives::NoDerivatives;
use gallery_library::files::LocalFiles;
use gallery_library::media::{self, CurrentFile};
use gallery_library::roots::{RootKind, ensure_root};
use gallery_library::testing::MediaFixture;
use gallery_library::{Error, Library, LibrarySettings};
use gallery_types::api::MediaSelection;
use gallery_types::api::media::{
    BulkOp, FlipAxis, RotateDirection, TakenAtInput, UpdateMediaRequest,
};
use gallery_types::{
    Adjustments, CropBox, Dimensions, Edits, GeoPoint, MediaFormat, MediaId, MediaKind,
    Orientation, Rating, RawDeveloper, Sha256Digest, TagId,
};

fn tz() -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::get("Europe/Moscow").unwrap()
}

fn scalar<T: gallery_db::rusqlite::types::FromSql>(conn: &Connection, sql: &str, id: MediaId) -> T {
    conn.query_row(sql, [id], |r| r.get(0)).unwrap()
}

#[test]
fn patch_updates_fields_and_logs_once() {
    let (conn, root) = conn();
    let id = photo(&conn, root, "a.jpg", Some("2024-05-17T12:00:00"));
    conn.execute(
        "INSERT INTO places (geoname_id, name, country, lat, lon) VALUES (1, 'X', 'RU', 1, 1)",
        [],
    )
    .unwrap();
    conn.execute("UPDATE media SET place_id = 1 WHERE id = ?1", [id])
        .unwrap();
    let seq = last_seq(&conn);
    let r = UpdateMediaRequest {
        title: Some(Some("  Белые ночи ".into())),
        comment: Some(Some("line1\nline2".into())),
        rating: Some(Rating::MAX),
        flagged: Some(true),
        hidden: Some(true),
        taken_at: Some(Some(TakenAtInput {
            local: "2024-05-17T15:00:00".parse().unwrap(),
            offset_min: None,
        })),
        location: Some(Some(GeoPoint {
            lat: 59.9,
            lon: 30.3,
            alt: Some(10.0),
        })),
        developer: None,
        current_file: None,
    };
    media::update(&conn, id, &r, &tz(), gallery_types::Visibility::All, NOW).unwrap();
    let d = media::detail(&conn, id).unwrap();
    assert_eq!(d.summary.title.as_deref(), Some("Белые ночи"));
    assert_eq!(d.comment.as_deref(), Some("line1\nline2"));
    assert_eq!(d.summary.rating, Rating::MAX);
    assert!(d.summary.flagged && d.summary.hidden);
    let t = d.summary.taken_at.unwrap();
    assert_eq!(
        t.utc,
        "2024-05-17T12:00:00Z".parse().unwrap(),
        "Moscow is UTC+3"
    );
    assert_eq!(t.offset_min, None);
    assert_eq!(d.location.unwrap().alt, Some(10.0));
    // A manual location replaces the stale place with the reverse-geocoded one (geo
    // hook), creating the place rows (country, division, locality) on the way.
    let place = d.place.expect("reverse-geocoded place");
    assert_eq!(
        (place.name.as_str(), place.country.as_str()),
        ("Saint Petersburg", "RU")
    );
    let src: String = scalar(&conn, "SELECT location_source FROM media WHERE id = ?1", id);
    assert_eq!(src, "manual");
    let logged = changes_after(&conn, seq);
    assert_eq!(logged.iter().filter(|c| c.0 == "place").count(), 3);
    assert_eq!(
        logged
            .into_iter()
            .filter(|c| c.0 == "media")
            .collect::<Vec<_>>(),
        vec![("media".into(), id.0, "update".into())]
    );

    // Repeating the same PATCH changes nothing and logs nothing.
    let seq = last_seq(&conn);
    media::update(&conn, id, &r, &tz(), gallery_types::Visibility::All, NOW).unwrap();
    assert!(changes_after(&conn, seq).is_empty());

    // null clears.
    let clear = UpdateMediaRequest {
        title: Some(None),
        comment: Some(Some("   ".into())),
        taken_at: Some(None),
        location: Some(None),
        ..Default::default()
    };
    media::update(
        &conn,
        id,
        &clear,
        &tz(),
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    let d = media::detail(&conn, id).unwrap();
    assert!(d.summary.title.is_none() && d.comment.is_none() && d.location.is_none());
    assert!(d.summary.taken_at.is_none());

    assert!(matches!(
        media::update(
            &conn,
            MediaId(999),
            &clear,
            &tz(),
            gallery_types::Visibility::All,
            NOW
        ),
        Err(Error::NotFound(_))
    ));
    let bad = UpdateMediaRequest {
        title: Some(Some("a\u{7}b".into())),
        ..Default::default()
    };
    assert!(matches!(
        media::update(&conn, id, &bad, &tz(), gallery_types::Visibility::All, NOW),
        Err(Error::Invalid { field: "title", .. })
    ));
    let bad = UpdateMediaRequest {
        location: Some(Some(GeoPoint {
            lat: 91.0,
            lon: 0.0,
            alt: None,
        })),
        ..Default::default()
    };
    assert!(matches!(
        media::update(&conn, id, &bad, &tz(), gallery_types::Visibility::All, NOW),
        Err(Error::Invalid {
            field: "location",
            ..
        })
    ));
}

#[test]
fn raw_developer_selects_the_development_file() {
    let (conn, root) = conn();
    let jpeg = photo(&conn, root, "a.jpg", None);
    let mut f = MediaFixture::new(root, "b.NEF");
    f.format = MediaFormat::Raw;
    let raw = f.insert(&conn, NOW).unwrap();
    conn.execute(
        "INSERT INTO media_files (media_id, role, root_id, rel_path, size, format, developer, created_at) \
         VALUES (?1, 'raw_development', ?2, 'b.JPG', 5, 'jpeg', 'camera', 0)",
        params![raw, root],
    )
    .unwrap();
    let dev = |d| UpdateMediaRequest {
        developer: Some(d),
        ..Default::default()
    };
    assert!(matches!(
        media::update(
            &conn,
            jpeg,
            &dev(RawDeveloper::Camera),
            &tz(),
            gallery_types::Visibility::All,
            NOW
        ),
        Err(Error::Invalid {
            field: "developer",
            ..
        })
    ));
    assert!(matches!(
        media::update(
            &conn,
            raw,
            &dev(RawDeveloper::Shotwell),
            &tz(),
            gallery_types::Visibility::All,
            NOW
        ),
        Err(Error::Invalid {
            field: "developer",
            ..
        })
    ));
    media::update(
        &conn,
        raw,
        &dev(RawDeveloper::Camera),
        &tz(),
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    let d = media::detail(&conn, raw).unwrap();
    assert_eq!(d.developer, Some(RawDeveloper::Camera));
    assert_eq!(d.summary.edits_rev, 1);
    assert!(d.files[1].current && !d.files[0].current);
    match media::current_file(&conn, raw).unwrap() {
        CurrentFile::Stored(s) => assert_eq!(s.location.rel_path, "b.JPG"),
        other => panic!("{other:?}"),
    }
    media::update(
        &conn,
        raw,
        &dev(RawDeveloper::Embedded),
        &tz(),
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    assert!(media::detail(&conn, raw).unwrap().files[0].current);
}

#[test]
fn edits_are_validated_versioned_and_reverted() {
    let (conn, root) = conn();
    let id = photo(&conn, root, "a.jpg", None);
    let crop = Edits {
        basis: Some(Dimensions {
            width: 4000,
            height: 3000,
        }),
        crop: Some(CropBox {
            left: 0,
            top: 0,
            right: 999,
            bottom: 499,
        }),
        ..Edits::default()
    };
    let r = media::put_edits(
        &conn,
        id,
        &crop,
        Some(0),
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    assert_eq!(r.edits_rev, 1);
    let s = media::detail(&conn, id).unwrap().summary;
    assert_eq!((s.width, s.height), (Some(1000), Some(500)));
    // Same document again: no new revision.
    assert_eq!(
        media::put_edits(&conn, id, &crop, None, gallery_types::Visibility::All, NOW)
            .unwrap()
            .edits_rev,
        1
    );
    assert!(matches!(
        media::put_edits(
            &conn,
            id,
            &crop,
            Some(0),
            gallery_types::Visibility::All,
            NOW
        ),
        Err(Error::EditConflict {
            current: 1,
            expected: 0
        })
    ));
    let mut bad = crop.clone();
    bad.basis = None;
    assert!(matches!(
        media::put_edits(&conn, id, &bad, None, gallery_types::Visibility::All, NOW),
        Err(Error::Invalid { field: "edits", .. })
    ));
    // An identity document is stored as NULL.
    let r = media::put_edits(
        &conn,
        id,
        &Edits::default(),
        None,
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    assert_eq!((r.edits, r.edits_rev), (None, 2));
    let json: Option<String> = scalar(&conn, "SELECT edits_json FROM media WHERE id = ?1", id);
    assert!(json.is_none());
    media::put_edits(&conn, id, &crop, None, gallery_types::Visibility::All, NOW).unwrap();
    let r = media::revert_edits(&conn, id, gallery_types::Visibility::All, NOW).unwrap();
    assert_eq!((r.edits, r.edits_rev), (None, 4));
    assert!(matches!(
        media::revert_edits(&conn, MediaId(77), gallery_types::Visibility::All, NOW),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn bulk_operations() {
    let (conn, root) = conn();
    let a = photo(&conn, root, "a.jpg", Some("2024-05-17T12:00:00"));
    let b = photo(&conn, root, "b.jpg", None);
    let missing = MediaId(9999);
    let run = |op: BulkOp, ids: &[MediaId]| {
        media::bulk(&conn, ids, &op, &tz(), gallery_types::Visibility::All, NOW).unwrap()
    };

    let o = run(
        BulkOp::SetRating {
            rating: Rating::new(3).unwrap(),
        },
        &[a, b, missing, a],
    );
    assert_eq!(o.changed, vec![a, b]);
    assert_eq!(o.skipped, vec![missing]);
    // Unchanged items are neither changed nor skipped.
    let o = run(
        BulkOp::SetRating {
            rating: Rating::new(3).unwrap(),
        },
        &[a, b],
    );
    assert!(o.changed.is_empty() && o.skipped.is_empty());

    let o = run(BulkOp::ShiftTakenAt { seconds: -3600 }, &[a, b]);
    assert_eq!((o.changed, o.skipped), (vec![a], vec![b]));
    let t = media::detail(&conn, a).unwrap().summary.taken_at.unwrap();
    assert_eq!(t.local.to_string(), "2024-05-17T11:00:00");

    let rotate = |d| BulkOp::Rotate { direction: d };
    run(rotate(RotateDirection::Cw), &[a]);
    let d = media::detail(&conn, a).unwrap();
    assert_eq!(d.edits.unwrap().orientation, Some(Orientation::RightTop));
    assert_eq!(
        (d.summary.width, d.summary.height),
        (Some(3000), Some(4000))
    );
    run(rotate(RotateDirection::Ccw), &[a]);
    let d = media::detail(&conn, a).unwrap();
    assert!(
        d.edits.is_none(),
        "back to the file's orientation = no edits"
    );
    assert_eq!(d.summary.edits_rev, 2);
    run(
        BulkOp::Flip {
            axis: FlipAxis::Horizontal,
        },
        &[a],
    );
    assert_eq!(
        media::detail(&conn, a).unwrap().edits.unwrap().orientation,
        Some(Orientation::TopRight)
    );
    let o = run(BulkOp::RevertEdits, &[a, b]);
    assert_eq!(o.changed, vec![a]);

    let o = run(
        BulkOp::SetDeveloper {
            developer: RawDeveloper::Camera,
        },
        &[a],
    );
    assert_eq!(o.skipped, vec![a], "not RAW");

    conn.execute(
        "INSERT INTO tags (name, name_key, created_at) VALUES ('T', 't', 0)",
        [],
    )
    .unwrap();
    let o = run(
        BulkOp::AddTags {
            tags: vec![TagId(1)],
        },
        &[a, b],
    );
    assert_eq!(o.changed, vec![a, b]);
    let o = run(
        BulkOp::RemoveTags {
            tags: vec![TagId(1)],
        },
        &[b],
    );
    assert_eq!(o.changed, vec![b]);
    assert!(matches!(
        media::bulk(
            &conn,
            &[a],
            &BulkOp::AddTags {
                tags: vec![TagId(5)]
            },
            &tz(),
            gallery_types::Visibility::All,
            NOW,
        ),
        Err(Error::Invalid { field: "tags", .. })
    ));

    let o = run(
        BulkOp::SetTitle {
            title: Some("Заголовок".into()),
        },
        &[a, b],
    );
    assert_eq!(o.changed.len(), 2);
    let o = run(
        BulkOp::SetTakenAt {
            taken_at: TakenAtInput {
                local: "2020-01-01T00:00:00".parse().unwrap(),
                offset_min: Some(0),
            },
        },
        &[a, b],
    );
    assert_eq!(o.changed.len(), 2);
    let o = run(BulkOp::SetLocation { location: None }, &[a]);
    assert!(o.changed.is_empty());
    let o = run(BulkOp::SetHidden { hidden: true }, &[a]);
    assert_eq!(o.changed, vec![a]);
    let o = run(BulkOp::SetFlagged { flagged: true }, &[b]);
    assert_eq!(o.changed, vec![b]);
    let o = run(
        BulkOp::SetComment {
            comment: Some("c".into()),
        },
        &[b],
    );
    assert_eq!(o.changed, vec![b]);
    assert!(matches!(
        media::bulk(
            &conn,
            &[a],
            &BulkOp::ShiftTakenAt { seconds: i64::MAX },
            &tz(),
            gallery_types::Visibility::All,
            NOW,
        ),
        Err(Error::Invalid { .. })
    ));
}

#[test]
fn rotate_and_flip_skip_videos_and_videos_are_delivered_as_stored() {
    let (conn, root) = conn();
    let a = photo(&conn, root, "a.jpg", None);
    let mut f = MediaFixture::new(root, "2024/v.mp4");
    f.kind = MediaKind::Video;
    f.format = MediaFormat::Mp4;
    let v = f.insert(&conn, NOW).unwrap();
    let run = |op: BulkOp| {
        media::bulk(
            &conn,
            &[a, v],
            &op,
            &tz(),
            gallery_types::Visibility::All,
            NOW,
        )
        .unwrap()
    };
    let o = run(BulkOp::Rotate {
        direction: RotateDirection::Cw,
    });
    assert_eq!((o.changed, o.skipped), (vec![a], vec![v]));
    let o = run(BulkOp::Flip {
        axis: FlipAxis::Vertical,
    });
    assert_eq!((o.changed, o.skipped), (vec![a], vec![v]));
    assert!(media::detail(&conn, v).unwrap().edits.is_none());
    // A video edited otherwise (an older import) still downloads as its stored file.
    media::put_edits(
        &conn,
        v,
        &Edits {
            orientation: Some(Orientation::RightTop),
            ..Edits::default()
        },
        None,
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    assert!(matches!(
        media::current_file(&conn, v).unwrap(),
        CurrentFile::Render { .. }
    ));
    match media::delivered_current(&conn, v).unwrap() {
        CurrentFile::Stored(s) => assert_eq!(s.location.rel_path, "2024/v.mp4"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        media::delivered_current(&conn, a).unwrap(),
        CurrentFile::Render { .. }
    ));
}

#[test]
fn bulk_set_adjustments() {
    let (conn, root) = conn();
    let a = photo(&conn, root, "a.jpg", None);
    let b = photo(&conn, root, "b.jpg", None);
    let mut f = MediaFixture::new(root, "2024/v.mp4");
    f.kind = MediaKind::Video;
    f.format = MediaFormat::Mp4;
    let v = f.insert(&conn, NOW).unwrap();
    let missing = MediaId(9999);
    let geometry = Edits {
        basis: Some(Dimensions {
            width: 4000,
            height: 3000,
        }),
        crop: Some(CropBox {
            left: 0,
            top: 0,
            right: 999,
            bottom: 499,
        }),
        orientation: Some(Orientation::RightTop),
        ..Edits::default()
    };
    media::put_edits(
        &conn,
        a,
        &geometry,
        None,
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    let adj = Adjustments {
        exposure: 1.5,
        saturation: -2.0,
        ..Adjustments::default()
    };
    let paste = |adjustments| BulkOp::SetAdjustments { adjustments };
    let rev = |id| media::detail(&conn, id).unwrap().summary.edits_rev;

    let seq = last_seq(&conn);
    let o = media::bulk(
        &conn,
        &[a, b, v, missing],
        &paste(Some(adj)),
        &tz(),
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    assert_eq!(o.changed, vec![a, b]);
    assert_eq!(
        o.skipped,
        vec![v, missing],
        "videos and missing ids are skipped"
    );
    let ch = changes_after(&conn, seq);
    assert!(ch.contains(&("media".into(), a.0, "update".into())));
    assert!(ch.contains(&("media".into(), b.0, "update".into())));
    assert!(!ch.iter().any(|c| c.1 == v.0));
    // Geometry is kept; only the adjustments are replaced.
    let e = media::detail(&conn, a).unwrap().edits.unwrap();
    assert_eq!(e.crop, geometry.crop);
    assert_eq!(e.orientation, Some(Orientation::RightTop));
    assert_eq!(e.adjustments, Some(adj));
    assert_eq!(rev(a), 2);
    assert_eq!(rev(b), 1);
    assert!(media::detail(&conn, v).unwrap().edits.is_none());

    // The same adjustments again: nothing changes, no new revision.
    let o = media::bulk(
        &conn,
        &[a, b],
        &paste(Some(adj)),
        &tz(),
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    assert!(o.changed.is_empty() && o.skipped.is_empty());
    assert_eq!((rev(a), rev(b)), (2, 1));

    // Identity adjustments clear them like `null`; an item left with no edits is NULL.
    let o = media::bulk(
        &conn,
        &[a, b],
        &paste(Some(Adjustments::default())),
        &tz(),
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    assert_eq!(o.changed, vec![a, b]);
    let e = media::detail(&conn, a).unwrap().edits.unwrap();
    assert_eq!((e.adjustments, e.crop), (None, geometry.crop));
    assert!(media::detail(&conn, b).unwrap().edits.is_none());
    let o = media::bulk(
        &conn,
        &[a, b],
        &paste(None),
        &tz(),
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    assert!(o.changed.is_empty());

    // Out of range: the whole request is refused, nothing is written.
    let bad = Adjustments {
        exposure: 99.0,
        ..Adjustments::default()
    };
    let before = last_seq(&conn);
    assert!(matches!(
        media::bulk(
            &conn,
            &[a, b],
            &paste(Some(bad)),
            &tz(),
            gallery_types::Visibility::All,
            NOW
        ),
        Err(Error::Invalid {
            field: "adjustments",
            ..
        })
    ));
    assert_eq!(last_seq(&conn), before);
    assert_eq!((rev(a), rev(b)), (3, 2));
}

#[test]
fn bulk_enhance_queues_one_job_per_photo() {
    let (conn, root) = conn();
    let a = photo(&conn, root, "a.jpg", None);
    let b = photo(&conn, root, "b.jpg", None);
    let mut f = MediaFixture::new(root, "2024/v.mp4");
    f.kind = MediaKind::Video;
    f.format = MediaFormat::Mp4;
    let v = f.insert(&conn, NOW).unwrap();
    let jobs = |conn: &Connection| -> Vec<(String, String)> {
        let mut stmt = conn
            .prepare("SELECT key, state FROM jobs WHERE kind = 'enhance' ORDER BY key")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let seq = last_seq(&conn);
    let o = media::bulk(
        &conn,
        &[a, v, b, MediaId(9999)],
        &BulkOp::Enhance,
        &tz(),
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    assert_eq!(o.changed, vec![a, b], "queued");
    assert_eq!(o.skipped, vec![v, MediaId(9999)]);
    assert_eq!(
        jobs(&conn),
        vec![
            (format!("media:{}", a.0), "queued".to_owned()),
            (format!("media:{}", b.0), "queued".to_owned()),
        ]
    );
    let payload: String = conn
        .query_row(
            "SELECT payload_json FROM jobs WHERE kind = 'enhance' AND key = ?1",
            [format!("media:{}", a.0)],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&payload).unwrap(),
        serde_json::json!({"media_id": a.0})
    );
    assert!(
        changes_after(&conn, seq).is_empty(),
        "nothing changes until a job ran"
    );
    // Queuing again reuses the items' jobs.
    let o = media::bulk(
        &conn,
        &[a, b],
        &BulkOp::Enhance,
        &tz(),
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    assert_eq!(o.changed, vec![a, b]);
    assert_eq!(jobs(&conn).len(), 2);
}

#[test]
fn enhance_results_are_applied_only_to_an_unchanged_source() {
    use gallery_library::media::{EnhanceApplied, apply_enhance, enhance_source};
    let (conn, root) = conn();
    let a = photo(&conn, root, "a.jpg", None);
    let geometry = Edits {
        orientation: Some(Orientation::RightTop),
        straighten_deg: Some(3.0),
        ..Edits::default()
    };
    media::put_edits(
        &conn,
        a,
        &geometry,
        None,
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    let adj = Adjustments {
        exposure: 0.5,
        shadows: 4.0,
        ..Adjustments::default()
    };
    let from = enhance_source(&conn, a).unwrap().unwrap();
    let seq = last_seq(&conn);
    assert_eq!(
        apply_enhance(&conn, a, &from, adj, NOW).unwrap(),
        EnhanceApplied::Applied(true)
    );
    let e = media::detail(&conn, a).unwrap().edits.unwrap();
    assert_eq!(e.adjustments, Some(adj));
    assert_eq!(
        (e.orientation, e.straighten_deg),
        (geometry.orientation, geometry.straighten_deg),
        "geometry is kept"
    );
    assert_eq!(
        changes_after(&conn, seq),
        vec![("media".into(), a.0, "update".into())]
    );
    assert_eq!(
        apply_enhance(&conn, a, &from, adj, NOW).unwrap(),
        EnhanceApplied::Applied(false)
    );

    // A different RAW developer (or current file) means a different source: not applied.
    conn.execute("UPDATE media SET developer = 'embedded' WHERE id = ?1", [a])
        .unwrap();
    let other = Adjustments {
        exposure: -1.0,
        ..Adjustments::default()
    };
    let rev = media::detail(&conn, a).unwrap().summary.edits_rev;
    assert_eq!(
        apply_enhance(&conn, a, &from, other, NOW).unwrap(),
        EnhanceApplied::SourceChanged
    );
    let d = media::detail(&conn, a).unwrap();
    assert_eq!(d.edits.unwrap().adjustments, Some(adj));
    assert_eq!(d.summary.edits_rev, rev);
    // So does a replaced master (another file or other content).
    conn.execute("UPDATE media SET developer = NULL WHERE id = ?1", [a])
        .unwrap();
    let from = enhance_source(&conn, a).unwrap().unwrap();
    conn.execute("UPDATE media SET sha256 = zeroblob(32) WHERE id = ?1", [a])
        .unwrap();
    assert_eq!(
        apply_enhance(&conn, a, &from, other, NOW).unwrap(),
        EnhanceApplied::SourceChanged
    );
    assert_eq!(
        apply_enhance(&conn, MediaId(9999), &from, other, NOW).unwrap(),
        EnhanceApplied::Gone
    );

    // An item rendered from a separate current file (edited version): an in-place
    // update of that row (another file, other content, gone offline) is a change too.
    conn.execute(
        "INSERT INTO media_files (media_id, role, root_id, rel_path, size, format, created_at) \
         VALUES (?1, 'edited', ?2, '2024/a_modified.jpg', 10, 'jpeg', 0)",
        params![a, root],
    )
    .unwrap();
    let fid = conn.last_insert_rowid();
    conn.execute(
        "UPDATE media SET current_file_id = ?2 WHERE id = ?1",
        params![a, fid],
    )
    .unwrap();
    for change in [
        "UPDATE media_files SET rel_path = '2024/a_modified_1.jpg' WHERE id = ?1",
        "UPDATE media_files SET size = 11 WHERE id = ?1",
        "UPDATE media_files SET sha256 = zeroblob(32) WHERE id = ?1",
        "UPDATE media_files SET offline = 1 WHERE id = ?1",
    ] {
        let from = enhance_source(&conn, a).unwrap().unwrap();
        conn.execute(change, [fid]).unwrap();
        assert_eq!(
            apply_enhance(&conn, a, &from, other, NOW).unwrap(),
            EnhanceApplied::SourceChanged,
            "{change}"
        );
    }
    let from = enhance_source(&conn, a).unwrap().unwrap();
    assert_eq!(
        apply_enhance(&conn, a, &from, other, NOW).unwrap(),
        EnhanceApplied::Applied(true),
        "unchanged source"
    );
}

#[test]
fn trash_and_restore() {
    let (conn, root) = conn();
    let a = photo(&conn, root, "a.jpg", None);
    let seq = last_seq(&conn);
    let o = media::trash(
        &conn,
        &[a, MediaId(50)],
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    assert_eq!((o.changed, o.skipped), (vec![a], vec![MediaId(50)]));
    assert_eq!(
        changes_after(&conn, seq),
        vec![("media".into(), a.0, "update".into())]
    );
    assert!(
        media::trash(&conn, &[a], gallery_types::Visibility::All, NOW)
            .unwrap()
            .changed
            .is_empty()
    );
    assert!(
        media::detail(&conn, a)
            .unwrap()
            .summary
            .trashed_at
            .is_some()
    );
    assert_eq!(
        media::restore(&conn, &[a], gallery_types::Visibility::All, NOW)
            .unwrap()
            .changed,
        vec![a]
    );
    assert!(
        media::detail(&conn, a)
            .unwrap()
            .summary
            .trashed_at
            .is_none()
    );
}

struct FileLib {
    _dir: tempfile::TempDir,
    root_path: std::path::PathBuf,
    trash: std::path::PathBuf,
    lib: Library,
    root: gallery_types::RootId,
}

async fn file_library() -> FileLib {
    let dir = tempfile::tempdir().unwrap();
    let root_path = dir.path().join("lib");
    let trash = dir.path().join("trash");
    std::fs::create_dir_all(root_path.join("2024")).unwrap();
    let db = db(dir.path());
    let rp = root_path.clone();
    let root = db
        .write(move |tx| ensure_root(tx, &rp, RootKind::Library, NOW))
        .await
        .unwrap();
    let lib = Library::new(
        db,
        LibrarySettings::for_tests(&trash),
        Arc::new(LocalFiles::new(&trash)),
        Arc::new(NoDerivatives),
    );
    FileLib {
        _dir: dir,
        root_path,
        trash,
        lib,
        root,
    }
}

impl FileLib {
    async fn add(&self, name: &str, sha: u8, trashed: bool) -> MediaId {
        let rel = format!("2024/{name}");
        std::fs::write(self.root_path.join(&rel), name.as_bytes()).unwrap();
        let mut f = MediaFixture::new(self.root, rel);
        f.sha256 = Some(Sha256Digest([sha; 32]));
        f.trashed_at = trashed.then_some(NOW);
        self.lib
            .db()
            .write(move |tx| f.insert(tx, NOW))
            .await
            .unwrap()
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.lib
            .db()
            .read(move |tx| {
                tx.query_row(sql, [], |r| r.get::<_, i64>(0))
                    .map_err(gallery_library::Error::from)
            })
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn an_item_whose_file_cannot_be_moved_stays_in_the_library() {
    let f = file_library().await;
    let a = f.add("a.jpg", 1, false).await;
    // The trash directory cannot be created: a regular file is in its place.
    std::fs::write(&f.trash, b"not a directory").unwrap();
    let r = f
        .lib
        .remove(vec![a], true, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    assert_eq!((r.affected, r.skipped), (0, vec![a]));
    assert!(f.root_path.join("2024/a.jpg").exists());
    assert_eq!(f.count("SELECT count(*) FROM media").await, 1);
    assert_eq!(f.count("SELECT count(*) FROM ignored_hashes").await, 0);
    // Once the trash directory is usable, a retry removes it.
    std::fs::remove_file(&f.trash).unwrap();
    let r = f
        .lib
        .remove(vec![a], true, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    assert_eq!(r.affected, 1);
    assert_eq!(std::fs::read(f.trash.join("2024/a.jpg")).unwrap(), b"a.jpg");
    // A file already gone does not block the removal of its row.
    let b = f.add("b.jpg", 2, true).await;
    std::fs::remove_file(f.root_path.join("2024/b.jpg")).unwrap();
    let r = f
        .lib
        .purge(
            gallery_types::api::MediaSelection { media: vec![b] },
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.affected, 1);
    assert_eq!(f.count("SELECT count(*) FROM media").await, 0);
}

#[tokio::test]
async fn a_partly_moved_item_is_put_back() {
    let f = file_library().await;
    let a = f.add("a.jpg", 1, false).await;
    std::fs::create_dir_all(f.root_path.join("side")).unwrap();
    std::fs::write(f.root_path.join("side/a.xmp"), b"xmp").unwrap();
    let root = f.root;
    f.lib
        .db()
        .write(move |tx| {
            tx.execute(
                "INSERT INTO media_files (media_id, role, root_id, rel_path, size, format, created_at) \
                 VALUES (?1, 'sidecar', ?2, 'side/a.xmp', 3, 'xmp', 0)",
                gallery_db::rusqlite::params![a, root],
            )
            .map_err(gallery_library::Error::from)
        })
        .await
        .unwrap();
    // The master moves, the sidecar cannot (a file blocks its trash directory).
    std::fs::create_dir_all(&f.trash).unwrap();
    std::fs::write(f.trash.join("side"), b"blocker").unwrap();
    let r = f
        .lib
        .remove(vec![a], true, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    assert_eq!((r.affected, r.skipped), (0, vec![a]));
    assert_eq!(
        std::fs::read(f.root_path.join("2024/a.jpg")).unwrap(),
        b"a.jpg"
    );
    assert!(!f.trash.join("2024/a.jpg").exists());
    assert!(f.root_path.join("side/a.xmp").exists());
    assert_eq!(f.count("SELECT count(*) FROM media").await, 1);
    std::fs::remove_file(f.trash.join("side")).unwrap();
    let r = f
        .lib
        .remove(vec![a], true, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    assert_eq!(r.affected, 1);
    assert!(f.trash.join("side/a.xmp").exists() && f.trash.join("2024/a.jpg").exists());
}

#[tokio::test]
async fn remove_keeps_or_trashes_files_and_ignores_hashes() {
    let f = file_library().await;
    let keep = f.add("keep.jpg", 1, false).await;
    let gone = f.add("gone.jpg", 2, false).await;
    let r = f
        .lib
        .remove(
            vec![keep, MediaId(77)],
            false,
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!((r.affected, r.skipped), (1, vec![MediaId(77)]));
    assert!(f.root_path.join("2024/keep.jpg").exists(), "files stay");
    let r = f
        .lib
        .remove(vec![gone], true, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    assert_eq!(r.affected, 1);
    assert!(!f.root_path.join("2024/gone.jpg").exists());
    assert_eq!(
        std::fs::read(f.trash.join("2024/gone.jpg")).unwrap(),
        b"gone.jpg"
    );
    assert_eq!(
        f.count("SELECT count(*) FROM ignored_hashes WHERE reason = 'removed'")
            .await,
        2
    );
    assert_eq!(f.count("SELECT count(*) FROM media").await, 0);
    assert_eq!(
        f.count("SELECT count(*) FROM change_log WHERE entity = 'media' AND op = 'delete'")
            .await,
        2
    );
}

#[tokio::test]
async fn purge_only_touches_trashed_items() {
    let f = file_library().await;
    let live = f.add("live.jpg", 1, false).await;
    let dead = f.add("dead.jpg", 2, true).await;
    let r = f
        .lib
        .purge(
            MediaSelection {
                media: vec![live, dead],
            },
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!((r.affected, r.skipped), (1, vec![live]));
    assert!(f.root_path.join("2024/live.jpg").exists());
    assert!(!f.root_path.join("2024/dead.jpg").exists());
    assert!(!f.trash.join("2024/dead.jpg").exists(), "purge unlinks");
}

#[tokio::test]
async fn duplicate_copies_file_metadata_and_tags() {
    let f = file_library().await;
    let a = f.add("a.jpg", 1, false).await;
    f.lib
        .db()
        .write(move |tx| {
            tx.execute(
                "INSERT INTO tags (name, name_key, created_at) VALUES ('T', 't', 0)",
                [],
            )?;
            tx.execute(
                "INSERT INTO media_tags (media_id, tag_id) VALUES (?1, 1)",
                [a],
            )?;
            tx.execute(
                "UPDATE media SET title = 'Копия', rating = 4 WHERE id = ?1",
                [a],
            )
            .map_err(gallery_library::Error::from)
        })
        .await
        .unwrap();
    let d = f
        .lib
        .duplicate(a, gallery_types::Visibility::All, NOW)
        .await
        .unwrap();
    assert_ne!(d.summary.id, a);
    assert_eq!(d.file_name, "a_1.jpg");
    assert_eq!(d.summary.title.as_deref(), Some("Копия"));
    assert_eq!(d.summary.rating, Rating::new(4).unwrap());
    assert_eq!(d.tags.len(), 1);
    assert_eq!(
        std::fs::read(f.root_path.join("2024/a_1.jpg")).unwrap(),
        b"a.jpg"
    );
    // An offline master cannot be duplicated.
    std::fs::remove_file(f.root_path.join("2024/a.jpg")).unwrap();
    assert!(matches!(
        f.lib
            .duplicate(a, gallery_types::Visibility::All, NOW)
            .await,
        Err(Error::Offline)
    ));
    assert!(matches!(
        f.lib
            .duplicate(MediaId(99), gallery_types::Visibility::All, NOW)
            .await,
        Err(Error::NotFound(_))
    ));
}

#[tokio::test]
async fn failed_duplicate_keeps_a_copy_another_row_adopted() {
    let f = file_library().await;
    let a = f.add("a.jpg", 1, false).await;
    // A concurrent adopter (reconcile, Shotwell import) commits a row for the copy's
    // name while the copy is being written: the duplicate's insert fails on the path.
    let root = f.root;
    f.lib
        .db()
        .write(move |tx| {
            let mut m = MediaFixture::new(root, "2024/a_1.jpg");
            m.sha256 = Some(Sha256Digest([1; 32]));
            m.insert(tx, NOW)
        })
        .await
        .unwrap();
    assert!(
        f.lib
            .duplicate(a, gallery_types::Visibility::All, NOW)
            .await
            .is_err()
    );
    assert_eq!(
        std::fs::read(f.root_path.join("2024/a_1.jpg")).unwrap(),
        b"a.jpg",
        "the adopting row's file stays"
    );
    // A row of other content at the copy's name (an offline item whose file is gone)
    // did not adopt it: the copy is removed rather than passed off as that item.
    let b = f.add("b.jpg", 2, false).await;
    f.lib
        .db()
        .write(move |tx| {
            let mut m = MediaFixture::new(root, "2024/b_1.jpg");
            m.sha256 = Some(Sha256Digest([9; 32]));
            m.insert(tx, NOW)
        })
        .await
        .unwrap();
    assert!(
        f.lib
            .duplicate(b, gallery_types::Visibility::All, NOW)
            .await
            .is_err()
    );
    assert!(!f.root_path.join("2024/b_1.jpg").exists());
}

#[tokio::test]
async fn bulk_is_chunked_and_rejects_oversized_selections() {
    let f = file_library().await;
    let root = f.root;
    let ids: Vec<MediaId> = f
        .lib
        .db()
        .write(move |tx| {
            (0..1203)
                .map(|i| MediaFixture::new(root, format!("x/{i}.jpg")).insert(tx, NOW))
                .collect::<Result<Vec<_>, _>>()
        })
        .await
        .unwrap();
    let r = f
        .lib
        .bulk(
            ids.clone(),
            BulkOp::SetFlagged { flagged: true },
            gallery_types::Visibility::All,
            NOW,
        )
        .await
        .unwrap();
    assert_eq!(r.affected, 1203);
    let too_many = vec![ids[0]; gallery_types::api::common::MAX_SELECTION + 1];
    assert!(matches!(
        f.lib
            .bulk(
                too_many,
                BulkOp::RevertEdits,
                gallery_types::Visibility::All,
                NOW
            )
            .await,
        Err(Error::Invalid { field: "media", .. })
    ));
}

/// Local files whose first move to the trash also hides `media` (an admin hiding the
/// item between the removal plan and the deletion of its row).
struct HidingFiles {
    inner: LocalFiles,
    db_path: std::path::PathBuf,
    media: MediaId,
    done: std::sync::atomic::AtomicBool,
}

impl gallery_library::files::LibraryFiles for HidingFiles {
    fn open(&self, loc: &gallery_library::files::FileLocation) -> std::io::Result<std::fs::File> {
        self.inner.open(loc)
    }
    fn move_to_trash(&self, loc: &gallery_library::files::FileLocation) -> std::io::Result<String> {
        if !self.done.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let conn = gallery_db::open_connection(
                &self.db_path,
                gallery_db::Access::ReadWrite,
                std::time::Duration::from_secs(5),
            )
            .unwrap();
            conn.execute("UPDATE media SET hidden = 1 WHERE id = ?1", [self.media])
                .unwrap();
        }
        self.inner.move_to_trash(loc)
    }
    fn restore_from_trash(
        &self,
        trash_rel: &str,
        loc: &gallery_library::files::FileLocation,
    ) -> std::io::Result<()> {
        self.inner.restore_from_trash(trash_rel, loc)
    }
    fn copy_beside(&self, loc: &gallery_library::files::FileLocation) -> std::io::Result<String> {
        self.inner.copy_beside(loc)
    }
    fn remove(&self, loc: &gallery_library::files::FileLocation) -> std::io::Result<()> {
        self.inner.remove(loc)
    }
}

/// A removal with `delete_files` deletes exactly the items its plan authorised: one
/// hidden between the plan and the deletion of its row is still removed (its files were
/// moved already), not reported skipped with its files left in the trash directory.
#[tokio::test]
async fn an_item_hidden_while_its_files_move_is_still_removed() {
    let f = file_library().await;
    let a = f.add("a.jpg", 1, false).await;
    let lib = Library::new(
        f.lib.db().clone(),
        LibrarySettings::for_tests(&f.trash),
        Arc::new(HidingFiles {
            inner: LocalFiles::new(&f.trash),
            db_path: f._dir.path().join("gallery.db"),
            media: a,
            done: false.into(),
        }),
        Arc::new(NoDerivatives),
    );
    let r = lib
        .remove(vec![a], true, gallery_types::Visibility::NotHidden, NOW)
        .await
        .unwrap();
    assert_eq!((r.affected, r.skipped), (1, vec![]));
    assert_eq!(f.count("SELECT count(*) FROM media").await, 0);
    assert!(!f.root_path.join("2024/a.jpg").exists());
    assert_eq!(std::fs::read(f.trash.join("2024/a.jpg")).unwrap(), b"a.jpg");
}
