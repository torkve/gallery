//! The schema-24 (Shotwell 0.32-shaped) variant, and column/table discovery in general.

mod common;

use common::{TempDir, build_db, has_issue, options, read, schema24_db};
use shotwell_import::{
    EventId, FaceId, IssueKind, MediaRef, Orientation, PhotoId, Severity, VideoId,
};

#[test]
fn schema24_is_read() {
    let dir = TempDir::new("schema24");
    let db = schema24_db(&dir);
    let out = read(&db, &options(&dir));
    let lib = &out.library;
    assert_eq!(lib.version.schema_version, Some(24));
    assert_eq!(out.report.of_kind(IssueKind::UnsupportedSchema).count(), 0);
    assert_eq!(out.report.of_kind(IssueKind::UnknownColumn).count(), 0);
    assert_eq!(out.report.of_kind(IssueKind::MissingColumn).count(), 0);
    assert_eq!(out.report.unmapped_rows(), 0);

    let p1 = lib.photo(PhotoId(1)).expect("photo 1");
    let gps = p1.gps.expect("gps columns");
    assert_eq!(gps.has_gps, Some(1));
    assert_eq!(
        (gps.latitude, gps.longitude),
        (Some(55.7539), Some(37.6208))
    );
    assert_eq!(p1.orientation, Orientation::RightTop);
    assert_eq!(p1.event_id, Some(EventId(1)));

    // NULL timestamps mean unset, just like 0 in schema 20.
    let p2 = lib.photo(PhotoId(2)).expect("photo 2");
    assert_eq!(
        (p2.file_mtime, p2.exposure_time, p2.time_created),
        (None, None, None)
    );
    assert_eq!(
        p2.gps.map(|g| (g.has_gps, g.latitude)),
        Some((Some(-1), None))
    );
    assert_eq!(
        p2.transformations.as_ref().and_then(|t| t.straighten),
        Some(-1.5)
    );
    assert_eq!(p2.import_id.map(|i| i.0), Some(1_714_550_100));

    let v = lib.video(VideoId(1)).expect("video");
    assert_eq!(
        (v.file_mtime, v.exposure_time, v.import_id, v.time_created),
        (None, None, None, None)
    );
    let e = lib.event(EventId(1)).expect("event");
    assert_eq!(e.time_created, None);
    assert_eq!(e.primary, Some(MediaRef::Photo(PhotoId(1))));

    assert_eq!(lib.faces[0].reference, Some(1));
    assert_eq!(lib.faces[0].time_created, None);
    let locs = &lib.face_locations;
    assert_eq!(locs.len(), 2);
    assert_eq!(locs[0].face_id, FaceId(1));
    assert_eq!(locs[0].vec.as_deref(), Some("0.1,-0.2,0.3"));
    assert_eq!((locs[0].guess, locs[1].guess), (Some(0), Some(1)));

    let tree = &lib.tag_tree;
    let attached: Vec<&str> = tree
        .attachments_of(MediaRef::Photo(PhotoId(1)))
        .filter_map(|a| tree.node(a.node).map(|n| n.path.as_str()))
        .collect();
    assert_eq!(attached, vec!["/Город/Парк"]);
    assert_eq!(lib.tombstones[0].time_created, None);
    assert_eq!(
        lib.tombstones[0].path.as_path().to_str(),
        Some("/srv/photos/2024/old.jpg")
    );
}

/// An old, partial database: tables missing, a column missing, an unknown extra column and
/// an unsupported schema version are all reported, and what exists is still read.
#[test]
fn discovery_on_partial_database() {
    let dir = TempDir::new("partial2");
    let db = build_db(
        &dir,
        &["CREATE TABLE VersionTable (id INTEGER PRIMARY KEY, schema_version INTEGER, app_version TEXT);
           INSERT INTO VersionTable VALUES (1, 16, '0.11.0');
           CREATE TABLE PhotoTable (id INTEGER PRIMARY KEY, filename TEXT,
               exposure_time INTEGER, orientation INTEGER, rating INTEGER, flags INTEGER,
               legacy_thing TEXT);
           INSERT INTO PhotoTable VALUES (1, '/srv/photos/a.jpg', 1000, 3, -5, 0, 'x');
           INSERT INTO PhotoTable VALUES (2, NULL, 1000, 3, 0, 0, 'x');
           INSERT INTO PhotoTable VALUES (3, 'relative/b.jpg', 'not a number', 3, 0, 0, 'x');"],
    );
    let out = read(&db, &options(&dir));
    assert_eq!(out.library.version.schema_version, Some(16));
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::UnsupportedSchema,
        "VersionTable",
        None
    ));
    assert!(has_issue(
        &out,
        Severity::Info,
        IssueKind::MissingTable,
        "VideoTable",
        None
    ));
    assert!(has_issue(
        &out,
        Severity::Info,
        IssueKind::MissingTable,
        "FaceTable",
        None
    ));
    assert!(has_issue(
        &out,
        Severity::Info,
        IssueKind::UnknownColumn,
        "PhotoTable",
        None
    ));
    assert!(
        out.report
            .issues
            .iter()
            .any(|i| i.kind == IssueKind::MissingColumn && i.column.as_deref() == Some("comment"))
    );
    assert_eq!(out.library.photos.len(), 2);
    let p1 = out.library.photo(PhotoId(1)).expect("photo 1");
    assert_eq!(p1.orientation, Orientation::BottomRight);
    assert_eq!(p1.rating.get(), -1);
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::RatingOutOfRange,
        "PhotoTable",
        Some(1)
    ));
    assert!(has_issue(
        &out,
        Severity::Error,
        IssueKind::InvalidValue,
        "PhotoTable",
        Some(2)
    ));
    let p3 = out.library.photo(PhotoId(3)).expect("photo 3");
    assert_eq!(p3.exposure_time, None);
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::InvalidValue,
        "PhotoTable",
        Some(3)
    ));
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::SuspiciousPath,
        "PhotoTable",
        Some(3)
    ));
    assert!(out.library.videos.is_empty() && out.library.tag_tree.nodes.is_empty());
    assert_eq!(out.report.counts.photos.rows, 3);
    assert_eq!(out.report.counts.photos.decoded, 2);
}
