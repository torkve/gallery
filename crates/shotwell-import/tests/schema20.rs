//! End-to-end decoding of the synthetic schema-20 library (tests/fixtures/shotwell).

mod common;

use common::{TempDir, has_issue, issues, options, read, schema20_db};
use shotwell_import::{
    AttachmentSource, BackingPhotoId, BackingRole, DateContext, EventId, FaceId, FileFormat,
    FlagState, IssueKind, MediaRef, MediaTypeContext, ModifiedContext, ModifiedState, Orientation,
    PhotoId, Rating, RatingContext, RawDeveloper, ReadOutcome, RedEyeInstance, SearchCondition,
    SearchMediaType, SearchOperator, SearchType, Severity, ShotwellTime, TagId, TagNode,
    TextContext, TombstoneReason, VideoId,
};

fn outcome() -> (TempDir, ReadOutcome) {
    let dir = TempDir::new("schema20");
    let db = schema20_db(&dir);
    let out = read(&db, &options(&dir));
    (dir, out)
}

fn photo(out: &ReadOutcome, id: i64) -> &shotwell_import::Photo {
    out.library.photo(PhotoId(id)).expect("photo")
}

fn node_paths(out: &ReadOutcome, media: MediaRef) -> Vec<(String, AttachmentSource)> {
    let tree = &out.library.tag_tree;
    let mut v: Vec<_> = tree
        .attachments_of(media)
        .map(|a| (tree.node(a.node).expect("node").path.clone(), a.source))
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

#[test]
fn version_and_counts() {
    let (_dir, out) = outcome();
    let v = &out.library.version;
    assert_eq!(v.schema_version, Some(20));
    assert_eq!(v.app_version.as_deref(), Some("0.30.14"));
    let c = &out.report.counts;
    assert_eq!((c.photos.rows, c.photos.decoded), (16, 16));
    assert_eq!((c.videos.rows, c.videos.decoded), (4, 4));
    assert_eq!((c.backing_photos.rows, c.backing_photos.decoded), (5, 5));
    assert_eq!((c.events.rows, c.events.decoded), (6, 6));
    assert_eq!((c.tags.rows, c.tags.decoded), (14, 13));
    assert_eq!(c.tag_nodes, 13);
    assert_eq!((c.faces.rows, c.faces.decoded), (3, 3));
    assert_eq!((c.face_locations.rows, c.face_locations.decoded), (7, 4));
    assert_eq!((c.saved_searches.rows, c.saved_searches.decoded), (4, 3));
    assert_eq!(
        (
            c.saved_search_conditions.rows,
            c.saved_search_conditions.decoded
        ),
        (26, 24)
    );
    assert_eq!((c.tombstones.rows, c.tombstones.decoded), (3, 3));
    assert_eq!(out.report.schema_version, Some(20));
    assert_eq!(out.report.of_kind(IssueKind::UnsupportedSchema).count(), 0);
    assert_eq!(out.report.of_kind(IssueKind::MissingTable).count(), 0);
    assert_eq!(out.report.of_kind(IssueKind::MissingColumn).count(), 0);
    assert_eq!(out.report.of_kind(IssueKind::UnknownColumn).count(), 0);
}

#[test]
fn exactly_the_planted_rows_are_unmapped() {
    let (_dir, out) = outcome();
    let mut errors: Vec<(&str, Option<i64>, IssueKind)> = out
        .report
        .with_severity(Severity::Error)
        .map(|i| (i.table, i.row_id, i.kind))
        .collect();
    errors.sort_by_key(|e| (e.0, e.1));
    assert_eq!(
        errors,
        vec![
            ("FaceLocationTable", Some(4), IssueKind::DanglingReference),
            ("FaceLocationTable", Some(5), IssueKind::DanglingReference),
            ("FaceLocationTable", Some(6), IssueKind::FaceGeometry),
            ("SavedSearchDBTable", Some(4), IssueKind::SavedSearch),
            (
                "SavedSearchDBTable_Text",
                Some(8),
                IssueKind::DanglingReference
            ),
            ("SavedSearchDBTable_Text", Some(9), IssueKind::SavedSearch),
            ("TagTable", Some(13), IssueKind::InvalidTagName),
        ]
    );
    assert_eq!(out.report.unmapped_rows(), 7);
}

#[test]
fn plain_photo() {
    let (_dir, out) = outcome();
    let p = photo(&out, 1);
    assert_eq!(
        p.path.as_path().to_str(),
        Some("/srv/photos/2019/07/14/IMG_0001.jpg")
    );
    assert!(p.path.is_utf8);
    assert_eq!(
        (p.width, p.height, p.filesize),
        (Some(4000), Some(3000), Some(2_345_678))
    );
    assert_eq!(p.exposure_time, Some(ShotwellTime(1_563_090_000)));
    assert_eq!(p.file_mtime, Some(ShotwellTime(1_563_100_500)));
    assert_eq!(p.time_created, Some(ShotwellTime(1_563_100_001)));
    assert_eq!(p.time_reimported, None);
    assert_eq!(p.import_id.map(|i| i.0), Some(1_563_100_000));
    assert_eq!(p.event_id, Some(EventId(1)));
    assert_eq!(p.orientation, Orientation::TopLeft);
    assert_eq!(p.rating.get(), 3);
    assert_eq!(p.effective_rating().get(), 3);
    assert_eq!(p.file_format, FileFormat::Jfif);
    assert_eq!(p.title.as_deref(), Some("Красная площадь"));
    assert_eq!(p.comment.as_deref(), Some("Вечер"));
    assert_eq!(p.md5.as_deref(), Some("d41d8cd98f00b204e9800998ecf8427e"));
    assert_eq!(p.thumbnail_md5.as_deref(), Some("aa11"));
    assert_eq!(p.exif_md5.as_deref(), Some("bb11"));
    assert_eq!(p.transformations, None);
    assert_eq!(p.editable_id, None);
    assert_eq!(p.developer, Some(RawDeveloper::Camera));
    assert_eq!(p.gps, None);
    assert!(!p.flags.trash() && !p.flags.flagged() && !p.metadata_dirty);
}

#[test]
fn edited_photo_with_all_transformations() {
    let (_dir, out) = outcome();
    let p = photo(&out, 2);
    assert_eq!(p.orientation, Orientation::RightTop);
    assert_eq!(p.original_orientation, Orientation::TopLeft);
    assert!(p.flags.flagged());
    assert_eq!(p.rating.get(), 5);
    assert!(p.metadata_dirty);
    assert_eq!(p.editable_id, Some(BackingPhotoId(1)));
    assert_eq!(p.time_reimported, Some(ShotwellTime(1_563_250_000)));
    let t = p.transformations.as_ref().expect("transformations");
    let crop = t.crop.expect("crop");
    assert_eq!(
        (crop.left, crop.top, crop.right, crop.bottom),
        (0, 191, 3196, 2385)
    );
    assert_eq!(
        t.redeye,
        Some(vec![
            RedEyeInstance {
                center: (1735, 1201),
                radius: 12
            },
            RedEyeInstance {
                center: (1890, 1188),
                radius: 11
            },
        ])
    );
    assert_eq!(t.straighten, Some(2.25));
    let adj = t.adjustments.expect("adjustments");
    // g_ascii_strtod stops at the locale comma, exactly like Shotwell.
    assert_eq!(adj.shadows, 4.0);
    assert_eq!(adj.exposure, 0.0);
    assert_eq!(adj.highlights, -4.0);
    assert_eq!(adj.saturation, 1.5);
    assert_eq!(adj.tint, -2.0);
    assert_eq!(adj.temperature, 0.0);
    assert_eq!(adj.contrast, 0.0);
    assert_eq!(adj.expansion, (0, 225));
    assert_eq!(t.unknown_groups().count(), 0);
    assert!(
        p.transformations_raw
            .as_deref()
            .is_some_and(|r| r.contains("shadows=4,77419"))
    );
    let quirks: Vec<_> = issues(&out, IssueKind::NumberQuirk, "PhotoTable", Some(2))
        .iter()
        .filter_map(|i| i.raw.clone())
        .collect();
    assert_eq!(quirks, vec!["4,77419", "-4,32258", "0,5"]);
    let backing = out
        .library
        .backing_photo(BackingPhotoId(1))
        .expect("backing 1");
    assert_eq!(backing.used_by, vec![(PhotoId(2), BackingRole::Editable)]);
}

#[test]
fn raw_photos_and_developments() {
    let (_dir, out) = outcome();
    let p = photo(&out, 3);
    assert_eq!(p.file_format, FileFormat::Raw);
    assert_eq!(p.developer, Some(RawDeveloper::Camera));
    assert_eq!(p.developments.camera, Some(BackingPhotoId(2)));
    assert_eq!(p.developments.embedded, Some(BackingPhotoId(3)));
    assert_eq!(p.developments.shotwell, Some(BackingPhotoId(4)));
    assert_eq!(
        p.developments.get(p.effective_developer()),
        Some(BackingPhotoId(2))
    );
    let lib = &out.library;
    let role = |id| {
        lib.backing_photo(BackingPhotoId(id))
            .map(|b| b.used_by.clone())
    };
    assert_eq!(
        role(2),
        Some(vec![(
            PhotoId(3),
            BackingRole::Development(RawDeveloper::Camera)
        )])
    );
    assert_eq!(
        role(3),
        Some(vec![(
            PhotoId(3),
            BackingRole::Development(RawDeveloper::Embedded)
        )])
    );
    assert_eq!(
        role(4),
        Some(vec![(
            PhotoId(3),
            BackingRole::Development(RawDeveloper::Shotwell)
        )])
    );
    assert_eq!(
        lib.backing_photo(BackingPhotoId(4))
            .and_then(|b| b.original_orientation),
        None
    );
    // The embedded preview lives outside the library root.
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::OutsideLibraryRoot,
        "BackingPhotoTable",
        Some(3)
    ));
    // Backing photo 5: nobody uses it; its orientation 9 is invalid.
    assert!(has_issue(
        &out,
        Severity::Info,
        IssueKind::BackingPhotoUsage,
        "BackingPhotoTable",
        Some(5)
    ));
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::OrientationOutOfRange,
        "BackingPhotoTable",
        Some(5)
    ));
    let b5 = lib.backing_photo(BackingPhotoId(5)).expect("backing 5");
    assert_eq!((b5.original_orientation, b5.time_created), (None, None));

    let p4 = photo(&out, 4);
    assert_eq!(
        p4.path.as_path().to_str(),
        Some("/srv/photos/2020/01/05/Ёлка.RW2")
    );
    assert_eq!(p4.orientation, Orientation::LeftBottom);
    assert_eq!(p4.developer, Some(RawDeveloper::Shotwell));
    assert_eq!(p4.developments, Default::default());
}

#[test]
fn flags_and_legacy_rating_bits() {
    let (_dir, out) = outcome();
    let hidden = photo(&out, 5);
    assert!(hidden.flags.hidden());
    assert_eq!(hidden.rating.get(), 2);
    assert_eq!(hidden.effective_rating(), Rating::REJECTED);
    let fav = photo(&out, 6);
    assert!(fav.flags.favourite());
    assert_eq!(fav.effective_rating(), Rating::FIVE);
    let trashed = photo(&out, 7);
    assert!(trashed.flags.trash() && trashed.is_unlinked());
    assert_eq!(trashed.event_id, None);
    assert_eq!(trashed.backlinks.tags, vec![TagId(3)]);
    assert_eq!(trashed.backlinks.events, vec![EventId(1)]);
    let offline = photo(&out, 8);
    assert!(offline.flags.offline());
    assert_eq!(offline.exposure_time, None, "0 means unset");
    let formats: Vec<FileFormat> = (8..=11).map(|id| photo(&out, id).file_format).collect();
    assert_eq!(
        formats,
        vec![
            FileFormat::Png,
            FileFormat::Tiff,
            FileFormat::Bmp,
            FileFormat::Gif
        ]
    );
}

#[test]
fn rows_decoded_with_warnings() {
    let (_dir, out) = outcome();
    let p = photo(&out, 12);
    assert_eq!(p.file_format, FileFormat::Unknown(7));
    assert_eq!(p.rating.get(), 5);
    assert_eq!(p.orientation, Orientation::TopLeft);
    assert_eq!(p.import_id, None);
    assert_eq!(p.developer, None);
    assert_eq!(p.effective_developer(), RawDeveloper::Camera);
    assert_eq!(p.flags.unknown_bits(), 0x100);
    for kind in [
        IssueKind::UnknownFileFormat,
        IssueKind::RatingOutOfRange,
        IssueKind::OrientationOutOfRange,
        IssueKind::UnknownFlags,
    ] {
        assert!(
            has_issue(&out, Severity::Warning, kind, "PhotoTable", Some(12)),
            "{kind:?}"
        );
    }
    // Backlinks on a live photo are ignored by Shotwell and contribute no attachment.
    assert!(has_issue(
        &out,
        Severity::Info,
        IssueKind::Backlinks,
        "PhotoTable",
        Some(12)
    ));
    assert!(node_paths(&out, MediaRef::Photo(PhotoId(12))).is_empty());

    let p = photo(&out, 13);
    assert_eq!(p.event_id, None);
    assert_eq!(p.editable_id, None);
    assert_eq!(p.developer, None);
    let dangling: Vec<_> = issues(&out, IssueKind::DanglingReference, "PhotoTable", Some(13))
        .iter()
        .map(|i| {
            (
                i.column.clone().unwrap_or_default(),
                i.raw.clone().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        dangling,
        vec![
            ("event_id".to_owned(), "999".to_owned()),
            ("editable_id".to_owned(), "77".to_owned())
        ]
    );
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::OutsideLibraryRoot,
        "PhotoTable",
        Some(13)
    ));
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::UnknownDeveloper,
        "PhotoTable",
        Some(13)
    ));

    let p = photo(&out, 14);
    assert!(!p.path.is_utf8);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        assert_eq!(
            p.path.as_path().as_os_str().as_bytes(),
            b"/srv/photos/misc/bad-\xff.jpg"
        );
    }
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::NonUtf8Path,
        "PhotoTable",
        Some(14)
    ));

    let p = photo(&out, 15);
    assert_eq!(p.transformations, None);
    assert_eq!(
        p.transformations_raw.as_deref(),
        Some("this is not a key file")
    );
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::KeyFileParse,
        "PhotoTable",
        Some(15)
    ));

    let p = photo(&out, 16);
    let t = p.transformations.as_ref().expect("transformations");
    assert_eq!(t.crop, None);
    assert_eq!(t.unknown_groups().collect::<Vec<_>>(), vec!["future"]);
    assert_eq!(
        t.groups
            .iter()
            .find(|g| g.name == "future")
            .and_then(|g| g.raw("foo")),
        Some("bar")
    );
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::TransformationDecode,
        "PhotoTable",
        Some(16)
    ));
    assert!(has_issue(
        &out,
        Severity::Info,
        IssueKind::UnknownTransformation,
        "PhotoTable",
        Some(16)
    ));
}

#[test]
fn videos() {
    let (_dir, out) = outcome();
    let lib = &out.library;
    let v1 = lib.video(VideoId(1)).expect("video 1");
    assert_eq!(v1.clip_duration, Some(33.4));
    assert!(v1.is_interpretable);
    assert_eq!(v1.event_id, Some(EventId(1)));
    assert_eq!(v1.title.as_deref(), Some("Салют"));
    assert_eq!(v1.rating.get(), 2);
    let v2 = lib.video(VideoId(2)).expect("video 2");
    assert!(v2.flags.trash() && v2.is_unlinked());
    assert_eq!(v2.backlinks.tags, vec![TagId(5)]);
    let v3 = lib.video(VideoId(3)).expect("video 3");
    assert!(v3.flags.flagged() && v3.flags.offline() && !v3.flags.trash());
    let v4 = lib.video(VideoId(4)).expect("video 4");
    assert!(!v4.is_interpretable);
    assert_eq!(v4.rating, Rating::REJECTED);
    assert_eq!(v4.exposure_time, None);
}

#[test]
fn events() {
    let (_dir, out) = outcome();
    let lib = &out.library;
    let e = |id| lib.event(EventId(id)).expect("event");
    assert_eq!(e(1).name.as_deref(), Some("Отпуск в Москве"));
    assert_eq!(e(1).primary, Some(MediaRef::Photo(PhotoId(1))));
    assert_eq!(e(1).comment.as_deref(), Some("Лето 2019"));
    assert_eq!(e(2).name, None);
    assert_eq!(
        e(2).primary,
        Some(MediaRef::Photo(PhotoId(3))),
        "legacy primary_photo_id"
    );
    assert_eq!(e(3).primary, Some(MediaRef::Video(VideoId(1))));
    assert_eq!(e(4).primary, None);
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::DanglingReference,
        "EventTable",
        Some(4)
    ));
    assert_eq!(e(5).primary, None);
    assert_eq!(e(5).primary_source_id_raw.as_deref(), Some("garbage"));
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::InvalidSourceId,
        "EventTable",
        Some(5)
    ));
    assert_eq!((e(6).name.as_deref(), e(6).time_created), (None, None));
}

#[test]
fn tag_tree_and_deepest_attachments() {
    let (_dir, out) = outcome();
    let lib = &out.library;
    let tree = &lib.tag_tree;
    let mut paths: Vec<&str> = tree.nodes.iter().map(|n| n.path.as_str()).collect();
    paths.sort_unstable();
    assert_eq!(
        paths,
        vec![
            "/Bad",
            "/Dup",
            "/Empty",
            "/Legacy",
            "/Orphan",
            "/Orphan/Child",
            "/Padded",
            "/Summer",
            "/Люди",
            "/Люди/Аня",
            "/Люди/Аня/Детство",
            "/Места",
            "/Места/Москва",
        ]
    );
    let child = tree.find_path("/Люди/Аня/Детство").expect("Детство");
    assert_eq!(child.name, "Детство");
    let parent = child.parent.and_then(|p| tree.node(p)).expect("parent");
    assert_eq!(parent.path, "/Люди/Аня");
    assert!(
        tree.find_path("/Orphan")
            .is_some_and(TagNode::is_synthesized)
    );
    assert_eq!(
        tree.find_path("/Dup").map(|n| n.rows.clone()),
        Some(vec![TagId(10), TagId(11)])
    );
    assert_eq!(tree.roots.len(), 9);

    use AttachmentSource::{Backlink, TagList};
    let p = |id| MediaRef::Photo(PhotoId(id));
    let s = |v: &[(&str, AttachmentSource)]| -> Vec<(String, AttachmentSource)> {
        v.iter().map(|(a, b)| ((*a).to_owned(), *b)).collect()
    };
    assert_eq!(
        node_paths(&out, p(1)),
        s(&[
            ("/Bad", TagList),
            ("/Legacy", TagList),
            ("/Люди/Аня", TagList),
            ("/Места/Москва", TagList)
        ])
    );
    assert_eq!(
        node_paths(&out, p(2)),
        s(&[
            ("/Dup", TagList),
            ("/Legacy", TagList),
            ("/Orphan/Child", TagList),
            ("/Summer", TagList)
        ])
    );
    assert_eq!(
        node_paths(&out, p(3)),
        s(&[("/Dup", TagList), ("/Summer", TagList), ("/Места", TagList)])
    );
    assert_eq!(node_paths(&out, p(4)), s(&[("/Люди/Аня/Детство", TagList)]));
    assert_eq!(node_paths(&out, p(7)), s(&[("/Люди", Backlink)]));
    assert_eq!(node_paths(&out, p(11)), s(&[("/Padded", TagList)]));
    assert_eq!(
        node_paths(&out, MediaRef::Video(VideoId(1))),
        s(&[("/Места/Москва", TagList)])
    );
    assert_eq!(
        node_paths(&out, MediaRef::Video(VideoId(2))),
        s(&[("/Summer", Backlink)])
    );

    // Raw rows keep the full lists, ancestors included.
    let row = |id| {
        lib.tags
            .iter()
            .find(|t| t.id == TagId(id))
            .expect("tag row")
    };
    assert_eq!(row(1).members.len(), 3);
    assert_eq!(row(6).members, vec![]);
    assert_eq!(row(6).photo_id_list_raw, None);
    assert_eq!(row(8).members, vec![p(1), p(2)]);
    assert_eq!(row(13).name, None);
    assert_eq!(row(13).node, None);
    assert_eq!(row(14).name.as_deref(), Some("Padded"));

    assert_eq!(
        issues(&out, IssueKind::InvalidIdListToken, "TagTable", Some(12)).len(),
        3
    );
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::DanglingReference,
        "TagTable",
        Some(12)
    ));
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::SynthesizedTagParent,
        "TagTable",
        Some(9)
    ));
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::MergedTagRows,
        "TagTable",
        Some(10)
    ));
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::TagNameNormalized,
        "TagTable",
        Some(14)
    ));
    assert_eq!(out.report.of_kind(IssueKind::TagInconsistency).count(), 1);
}

#[test]
fn faces() {
    let (_dir, out) = outcome();
    let lib = &out.library;
    let names: Vec<&str> = lib.faces.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, vec!["Аня", "Борис", "Unused"]);
    let ids: Vec<i64> = lib.face_locations.iter().map(|l| l.id.0).collect();
    assert_eq!(ids, vec![1, 2, 3, 7]);
    let loc = &lib.face_locations[0];
    assert_eq!((loc.face_id, loc.photo_id), (FaceId(1), PhotoId(4)));
    assert_eq!(loc.geometry.center_x, 0.25);
    let photo = lib.photo(loc.photo_id).expect("photo 4");
    let b = loc.geometry.to_oriented(photo.orientation);
    let close = |a: f64, b: f64| (a - b).abs() < 1e-12;
    assert!(
        close(b.left, 0.32) && close(b.top, 0.70) && close(b.width, 0.16) && close(b.height, 0.10),
        "{b:?}"
    );
    let comma = &lib.face_locations[3];
    assert_eq!(comma.geometry.center_x, 0.0, "0,5 reads as 0");
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::NumberQuirk,
        "FaceLocationTable",
        Some(7)
    ));
    assert_eq!(loc.vec, None);
    assert_eq!(lib.faces[0].reference, None);
}

#[test]
fn saved_searches() {
    let (_dir, out) = outcome();
    let lib = &out.library;
    let names: Vec<(&str, SearchOperator)> = lib
        .saved_searches
        .iter()
        .map(|s| (s.name.as_str(), s.operator))
        .collect();
    assert_eq!(
        names,
        vec![
            ("Все условия", SearchOperator::All),
            ("Any rating", SearchOperator::Any),
            ("Not flagged", SearchOperator::None),
        ]
    );
    let all = &lib.saved_searches[0].conditions;
    assert_eq!(all.len(), 14);
    assert_eq!(
        all[0],
        SearchCondition::Text {
            row_id: 1,
            search_type: SearchType::Title,
            context: TextContext::Contains,
            text: Some("море".to_owned()),
        }
    );
    assert!(all.contains(&SearchCondition::Text {
        row_id: 3,
        search_type: SearchType::Face,
        context: TextContext::IsSet,
        text: None,
    }));
    assert!(all.contains(&SearchCondition::MediaType {
        row_id: 1,
        search_type: SearchType::MediaType,
        context: MediaTypeContext::Is,
        media_type: SearchMediaType::PhotoRaw,
    }));
    assert!(all.contains(&SearchCondition::Flagged {
        row_id: 1,
        search_type: SearchType::FlagState,
        state: FlagState::Flagged,
    }));
    assert!(all.contains(&SearchCondition::Modified {
        row_id: 2,
        search_type: SearchType::ModifiedState,
        context: ModifiedContext::HasNo,
        state: ModifiedState::ExternalChanges,
    }));
    assert!(all.contains(&SearchCondition::Rating {
        row_id: 1,
        search_type: SearchType::Rating,
        rating: Rating::new(3).expect("rating"),
        context: RatingContext::AndHigher,
    }));
    assert!(all.contains(&SearchCondition::Date {
        row_id: 1,
        search_type: SearchType::Date,
        context: DateContext::Between,
        date_one: ShotwellTime(1_546_300_800),
        date_two: ShotwellTime(1_577_836_800),
    }));
    // Load order: text, media type, flagged, modified, rating, date.
    let kinds: Vec<u8> = all
        .iter()
        .map(|c| match c {
            SearchCondition::Text { .. } => 0,
            SearchCondition::MediaType { .. } => 1,
            SearchCondition::Flagged { .. } => 2,
            SearchCondition::Modified { .. } => 3,
            SearchCondition::Rating { .. } => 4,
            SearchCondition::Date { .. } => 5,
        })
        .collect();
    assert!(kinds.windows(2).all(|w| w[0] <= w[1]));
    assert_eq!(lib.saved_searches[1].conditions.len(), 9);
    assert_eq!(lib.saved_searches[2].conditions.len(), 1);
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::SavedSearch,
        "SavedSearchDBTable_Text",
        Some(10)
    ));
}

#[test]
fn tombstones() {
    let (_dir, out) = outcome();
    let reasons: Vec<TombstoneReason> = out.library.tombstones.iter().map(|t| t.reason).collect();
    assert_eq!(
        reasons,
        vec![
            TombstoneReason::RemovedByUser,
            TombstoneReason::AutoDetectedDuplicate,
            TombstoneReason::RemovedByUser
        ]
    );
    assert_eq!(out.library.tombstones[1].md5.as_deref(), Some("md5-dupe"));
    assert!(has_issue(
        &out,
        Severity::Warning,
        IssueKind::InvalidValue,
        "TombstoneTable",
        Some(3)
    ));
}

#[test]
fn report_is_serializable() {
    fn assert_serialize<T: serde::Serialize>(_: &T) {}
    let (_dir, out) = outcome();
    assert_serialize(&out.report);
}
