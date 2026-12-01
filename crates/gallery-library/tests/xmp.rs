//! `.xmp` sidecars (`library.xmp_sidecars`): content, ownership, the change-log sweep.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::NOW;
use gallery_db::rusqlite::{Connection, params};
use gallery_library::roots::{RootKind, ensure_root};
use gallery_library::tags::{self, TagTree};
use gallery_library::testing::MediaFixture;
use gallery_library::xmp::{self, Curated, Written};
use gallery_types::api::tags::{CreateTagRequest, UpdateTagRequest};
use gallery_types::{MediaId, RootId, TagId};

fn setup() -> (Connection, tempfile::TempDir, RootId) {
    let (conn, _) = common::conn();
    let dir = tempfile::tempdir().unwrap();
    let root = ensure_root(&conn, dir.path(), RootKind::Library, NOW).unwrap();
    std::fs::create_dir_all(dir.path().join("2024")).unwrap();
    (conn, dir, root)
}

fn tag(conn: &Connection, path: &str) -> TagId {
    let r = CreateTagRequest {
        path: Some(path.into()),
        ..CreateTagRequest::default()
    };
    tags::create(conn, &r, NOW).unwrap().0.id
}

fn sidecar(dir: &tempfile::TempDir, rel: &str) -> Option<String> {
    std::fs::read_to_string(dir.path().join(rel)).ok()
}

/// Runs the sweep to completion the way the job does.
fn sweep(conn: &Connection) -> usize {
    let mut total = 0;
    for _ in 0..20 {
        let step = xmp::next_step(conn, NOW).unwrap();
        let report = xmp::write_all(&step.plans);
        total += report.written;
        xmp::commit_step(
            conn,
            &xmp::after_writes(step.next, &report.failed, NOW),
            NOW,
        )
        .unwrap();
        if !step.more {
            break;
        }
    }
    total
}

#[test]
fn render_escapes_and_lists_tag_paths() {
    let c = Curated {
        title: Some("Белые <ночи> & \"мосты\"".into()),
        comment: Some("line\u{1}".into()),
        rating: -1,
        tags: vec![
            vec!["Albums".into(), "Дача".into()],
            vec!["Albums".into(), "Море".into()],
        ],
    };
    let x = xmp::render(&c);
    assert!(x.contains("gallery:Writer=\"gallery\""));
    assert!(x.contains("xmp:Rating=\"-1\""));
    assert!(x.contains("Белые &lt;ночи&gt; &amp; &quot;мосты&quot;"));
    assert!(x.contains(">line</rdf:li>"));
    assert!(x.contains("<rdf:li>Albums|Дача</rdf:li>"));
    // Every name once in dc:subject.
    assert_eq!(x.matches("<rdf:li>Albums</rdf:li>").count(), 1);
    assert!(x.contains("<rdf:li>Море</rdf:li>"));
}

#[test]
fn sidecars_follow_changes_and_never_replace_foreign_files() {
    let (conn, dir, root) = setup();
    let a = MediaFixture {
        title: Some("Закат".into()),
        rating: 4,
        ..MediaFixture::new(root, "2024/A.JPG")
    }
    .insert(&conn, NOW)
    .unwrap();
    let b = MediaFixture::new(root, "2024/B.JPG")
        .insert(&conn, NOW)
        .unwrap();
    let foreign = MediaFixture {
        title: Some("x".into()),
        ..MediaFixture::new(root, "2024/C.JPG")
    }
    .insert(&conn, NOW)
    .unwrap();
    std::fs::write(
        dir.path().join("2024/C.JPG.xmp"),
        "<x:xmpmeta>darktable</x:xmpmeta>",
    )
    .unwrap();
    let dacha = tag(&conn, "Albums/Дача");
    tags::attach_one(
        &conn,
        dacha,
        &[a],
        true,
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();

    // First run: a full pass. B has nothing curated: no sidecar is created.
    assert_eq!(sweep(&conn), 1);
    let x = sidecar(&dir, "2024/A.JPG.xmp").unwrap();
    assert!(x.contains("Закат") && x.contains("xmp:Rating=\"4\"") && x.contains("Albums|Дача"));
    assert!(sidecar(&dir, "2024/B.JPG.xmp").is_none());
    assert_eq!(
        sidecar(&dir, "2024/C.JPG.xmp").unwrap(),
        "<x:xmpmeta>darktable</x:xmpmeta>"
    );
    // Nothing changed: nothing rewritten.
    assert_eq!(sweep(&conn), 0);

    // A media change is followed through the change log.
    conn.execute("UPDATE media SET rating = 2 WHERE id = ?1", [b])
        .unwrap();
    gallery_db::changelog::record_change(
        &conn,
        gallery_types::ChangeEntity::Media,
        b.0,
        gallery_types::ChangeOp::Update,
        gallery_db::changelog::ChangeScope::Public,
        NOW,
    )
    .unwrap();
    assert_eq!(sweep(&conn), 1);
    assert!(
        sidecar(&dir, "2024/B.JPG.xmp")
            .unwrap()
            .contains("xmp:Rating=\"2\"")
    );

    // Renaming a tag rewrites the sidecars beneath it (full pass).
    let albums = TagTree::load(&conn).unwrap().lineage(dacha).unwrap()[0];
    tags::update(
        &conn,
        albums,
        &UpdateTagRequest {
            name: Some("Альбомы".into()),
            ..UpdateTagRequest::default()
        },
        NOW,
    )
    .unwrap();
    assert_eq!(sweep(&conn), 1);
    assert!(
        sidecar(&dir, "2024/A.JPG.xmp")
            .unwrap()
            .contains("Альбомы|Дача")
    );
    let _ = foreign;
}

#[test]
fn write_sidecar_outcomes() {
    let (conn, dir, root) = setup();
    let id: MediaId = MediaFixture {
        comment: Some("c".into()),
        ..MediaFixture::new(root, "2024/D.JPG")
    }
    .insert(&conn, NOW)
    .unwrap();
    let tree = TagTree::load(&conn).unwrap();
    let mut plan = xmp::plan(&conn, &tree, id).unwrap().unwrap();
    assert_eq!(plan.location.rel_path, "2024/D.JPG.xmp");
    assert_eq!(xmp::write_sidecar(&plan).unwrap(), Written::Written);
    assert_eq!(xmp::write_sidecar(&plan).unwrap(), Written::Unchanged);
    // Ours, now with nothing curated: updated (not left stale).
    plan.curated = Curated::default();
    assert_eq!(xmp::write_sidecar(&plan).unwrap(), Written::Written);
    assert!(!sidecar(&dir, "2024/D.JPG.xmp").unwrap().contains(">c<"));
    // No temporary files are left behind.
    let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("2024"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains("gallery-tmp"))
        .collect();
    assert!(leftovers.is_empty());
    // A path escaping the root is refused.
    plan.location.rel_path = "../x.xmp".into();
    assert!(xmp::write_sidecar(&plan).is_err());
    let _ = conn.execute("SELECT 1", params![]);
}

#[test]
fn failed_writes_are_kept_for_a_retry() {
    let (conn, dir, root) = setup();
    let id = MediaFixture {
        title: Some("t".into()),
        ..MediaFixture::new(root, "missing-dir/E.JPG")
    }
    .insert(&conn, NOW)
    .unwrap();
    // The directory of the master does not exist: the write fails and is retried.
    assert_eq!(sweep(&conn), 0);
    let state: String = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            [xmp::STATE_KEY],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        state.contains(&format!("\"pending\":[{}]", id.0)),
        "{state}"
    );
    std::fs::create_dir_all(dir.path().join("missing-dir")).unwrap();
    assert_eq!(sweep(&conn), 1);
    assert!(sidecar(&dir, "missing-dir/E.JPG.xmp").is_some());
}

#[test]
fn overflowing_failures_schedule_a_delayed_full_pass() {
    let failed: Vec<i64> = (1..=1500).collect();
    let next = xmp::after_writes(xmp::SweepState::default(), &failed, NOW);
    assert_eq!(next.pending.len(), 1000);
    let at = next.full_pass_at.expect("a full pass is scheduled");
    assert!(at > NOW);
    // Due later: the next step starts the full pass.
    let (conn, _dir, _root) = setup();
    xmp::commit_step(&conn, &next, NOW).unwrap();
    assert!(
        xmp::next_step(&conn, NOW)
            .unwrap()
            .next
            .full_pass_at
            .is_some()
    );
    let later = at.saturating_add(std::time::Duration::from_secs(1));
    let step = xmp::next_step(&conn, later).unwrap();
    assert_eq!(step.next.full_pass_at, None);
}

/// Ownership is the namespaced attribute on the top-level `rdf:Description`, not the
/// marker text: a foreign sidecar quoting it in a title is never replaced.
#[test]
fn ownership_is_the_namespaced_attribute_not_the_text() {
    let (conn, dir, root) = setup();
    let id: MediaId = MediaFixture {
        title: Some("ours".into()),
        ..MediaFixture::new(root, "2024/E.JPG")
    }
    .insert(&conn, NOW)
    .unwrap();
    let tree = TagTree::load(&conn).unwrap();
    let plan = xmp::plan(&conn, &tree, id).unwrap().unwrap();
    // What we write is recognised as ours.
    assert!(xmp::is_ours(&xmp::render(&plan.curated)));
    let foreign_title = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about="" xmlns:dc="http://purl.org/dc/elements/1.1/">
   <dc:title><rdf:Alt><rdf:li xml:lang="x-default">gallery:Writer="gallery"</rdf:li></rdf:Alt></dc:title>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>"#;
    // The marker as an attribute of another namespace (same prefix, other URI).
    let other_ns = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:gallery="urn:someone-else" gallery:Writer="gallery"/></rdf:RDF></x:xmpmeta>"#;
    // Nested deeper than the top-level description.
    let nested = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description><rdf:Bag><rdf:Description xmlns:g="urn:x-gallery:xmp:1.0/" g:Writer="gallery"/></rdf:Bag></rdf:Description></rdf:RDF></x:xmpmeta>"#;
    // A different prefix for our namespace is still ours.
    let other_prefix = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:g="urn:x-gallery:xmp:1.0/" g:Writer="gallery"/></rdf:RDF></x:xmpmeta>"#;
    assert!(!xmp::is_ours(foreign_title));
    assert!(!xmp::is_ours(other_ns));
    assert!(!xmp::is_ours(nested));
    assert!(!xmp::is_ours("gallery:Writer=\"gallery\" <not xml"));
    assert!(xmp::is_ours(other_prefix));
    // Malformed after the marker: truncated, or a broken attribute.
    let ours = xmp::render(&plan.curated);
    let cut = ours.find("</rdf:RDF>").unwrap();
    assert!(!xmp::is_ours(&ours[..cut]));
    let broken_attr = other_prefix.replace("g:Writer=\"gallery\"", "g:Writer=\"gallery\" bad=x");
    assert!(!xmp::is_ours(&broken_attr));
    // A second root element, or text outside the root.
    assert!(!xmp::is_ours(&format!(
        "{other_prefix}<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"/>"
    )));
    assert!(!xmp::is_ours(&format!("{other_prefix}trailing text")));
    // An undeclared prefix anywhere is not namespace-well-formed.
    let undeclared =
        other_prefix.replace("/></rdf:RDF>", "><bad:child/></rdf:Description></rdf:RDF>");
    assert!(!xmp::is_ours(&undeclared));
    let bad_attr_elsewhere = other_prefix.replace(
        "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">",
        "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\" bad:attr=\"x\">",
    );
    assert!(!xmp::is_ours(&bad_attr_elsewhere));
    assert!(!xmp::is_ours(&format!("{other_prefix}&amp;")));

    let path = dir.path().join("2024/E.JPG.xmp");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, foreign_title).unwrap();
    assert_eq!(xmp::write_sidecar(&plan).unwrap(), Written::Foreign);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), foreign_title);
    // Our packet followed by more than a sidecar's worth of foreign bytes, or by
    // invalid UTF-8: foreign.
    let mut big = xmp::render(&plan.curated).into_bytes();
    big.extend(std::iter::repeat_n(b' ', 2 << 20));
    big.extend_from_slice(b"<foreign/>");
    std::fs::write(&path, &big).unwrap();
    assert_eq!(xmp::write_sidecar(&plan).unwrap(), Written::Foreign);
    let mut bad = xmp::render(&plan.curated).into_bytes();
    bad.extend_from_slice(b"\xff");
    std::fs::write(&path, &bad).unwrap();
    assert_eq!(xmp::write_sidecar(&plan).unwrap(), Written::Foreign);
    assert_eq!(std::fs::read(&path).unwrap(), bad);
}
