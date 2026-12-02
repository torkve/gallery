//! Hidden media exist only for administrators: a leak harness over the whole route
//! catalogue.
//!
//! Every route of `gallery_types::api::catalog::routes()` is classified by [`probe`]
//! (an unclassified route panics, so a new route forces a decision), then:
//!
//! 1. by-id and selection routes answer a non-admin's request naming the hidden item
//!    exactly as the same request naming an id that does not exist, and leave the
//!    hidden item untouched; as an admin the two differ (the probe reaches the item);
//! 2. listings answer a non-admin identically on a library with and without the hidden
//!    items, and never carry the hidden ids or the sentinel text;
//! 3. `hidden=true|only` is refused to non-admins on every route whose query has the
//!    media `hidden` filter, as are `PATCH {hidden}` and the bulk `set_hidden`;
//! 4. the change feed tells non-admins nothing about hidden items.
//!
//! [`KNOWN_LEAKY`] lists the checks that still fail; it must end empty.

use std::collections::BTreeSet;

use axum::body::Body;
use axum::http::StatusCode;
use schemars::SchemaGenerator;
use serde_json::{Value, json};

use gallery_library::roots::{RootKind, ensure_root};
use gallery_library::testing::{MediaFixture, insert_device_roll, insert_roll};
use gallery_server::testing::{TEST_NOW, TestApp, TestResponse, browser_request};
use gallery_types::api::ErrorCode;
use gallery_types::api::catalog::{self, Body as SpecBody, RouteSpec};
use gallery_types::{MediaId, MediaKind, Sha256Digest};

const PRINCIPAL: &str = "x-gallery-dev-principal";

/// The hidden item.
const H: i64 = 900_001;
/// A hidden item in the trash.
const TH: i64 = 900_002;
/// A media id that does not exist.
const ABSENT: i64 = 900_077;
/// Another one, standing in for [`TH`].
const ABSENT_TRASHED: i64 = 900_078;
/// A confirmed face of person X on H.
const H_FACE: i64 = 900_101;
/// An unassigned face on H, in cluster [`CLUSTER`].
const H_FACE2: i64 = 900_102;
/// A face id that does not exist.
const ABSENT_FACE: i64 = 900_177;
/// The attached (edited) file of H.
const H_FILE: i64 = 900_201;
/// The cluster label shared by a face of V and one of H.
const CLUSTER: i64 = 7;
/// The owner of [`D_H`] (in both libraries).
const PHONE_OWNER: i64 = 42;
/// The paired phone whose import roll holds H and TH (in both libraries; in the one
/// without hidden items its roll is empty).
const D_H: i64 = 43;
/// Title and comment of the hidden items.
const SENTINEL: &str = "H-SENTINEL";

/// Listings whose answer depends on the caller's visibility; every other listing and
/// aggregate leaves hidden media out for administrators too.
const ROLE_AWARE: [&str; 3] = ["GET /duplicates", "GET /changes", "GET /changes/head"];

const NON_ADMINS: [&str; 4] = [
    "viewer",
    "editor",
    "device:library@viewer",
    "device:library@editor",
];

/// Checks that still fail, by name (`<check>:<route label>`): empty, and it must stay
/// so. (It began as the characterisation of the routes that leaked before hidden media
/// became admin-only.) A listed check that passes fails the test, so it cannot go
/// stale.
const KNOWN_LEAKY: &[&str] = &[];

/// How a route is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    /// Exposes no media (with the reason).
    NoMedia(&'static str),
    /// Administrators only: nothing to hide from them.
    AdminOnly,
    /// Addresses one media item (the named path or body parameter).
    ById(&'static str),
    /// Addresses one face (the named path or body parameter).
    FaceById(&'static str),
    /// Takes a selection of media ids (JSON pointer of the id list).
    Selection(&'static str),
    /// Export tickets: issued for a selection, resolved when redeemed.
    Ticket,
    /// Lists or aggregates media (compared with and without the hidden items).
    Listing,
    /// Device uploads and sync: `tests/phone_sync.rs`
    /// (`hidden_items_for_an_editors_phone_and_browser`).
    Upload,
}

/// The classification of every catalogue route. Panics on a route it does not know.
fn probe(r: &RouteSpec) -> Probe {
    use Probe::*;
    let label = r.label();
    if r.path.starts_with("/admin/") {
        return AdminOnly;
    }
    if r.path.starts_with("/auth/") || r.path.starts_with("/account") {
        return NoMedia("authentication and own account");
    }
    if r.path.starts_with("/devices/") {
        return NoMedia("device pairing and tokens");
    }
    if r.path.starts_with("/searches") {
        return NoMedia("saved searches hold a query, never media or counts");
    }
    if r.path.starts_with("/uploads") || r.path.starts_with("/sync/") {
        return Upload;
    }
    match label.as_str() {
        "GET /health" => NoMedia("liveness"),
        "GET /media" | "GET /media/buckets" | "GET /media/folders" | "GET /media/origins" => {
            Listing
        }
        "GET /media/tags" => ById("ids"),
        "GET /media/{id}"
        | "PATCH /media/{id}"
        | "PUT /media/{id}/edits"
        | "DELETE /media/{id}/edits"
        | "POST /media/{id}/edits/enhance"
        | "POST /media/{id}/render-preview"
        | "POST /media/{id}/versions"
        | "POST /media/{id}/duplicate"
        | "GET /media/{id}/thumb/{size}"
        | "GET /media/{id}/preview"
        | "GET /media/{id}/original"
        | "GET /media/{id}/stream"
        | "GET /media/{id}/files/{file_id}"
        | "GET /media/{id}/download"
        | "POST /media/{id}/faces" => ById("id"),
        "POST /media/bulk"
        | "POST /media/trash"
        | "POST /media/restore"
        | "POST /media/remove"
        | "POST /media/purge"
        | "POST /export" => Selection("/media"),
        "POST /export/tickets" | "GET /export/tickets/{ticket}" => Ticket,
        "GET /duplicates" => Listing,
        "GET /events" | "GET /events/{id}" | "PATCH /events/{id}" | "POST /events/merge" => Listing,
        "POST /events" | "POST /events/{id}/split" => Selection("/media"),
        "POST /events/{id}/primary" => ById("media_id"),
        "DELETE /events/{id}" => NoMedia("204 without a body"),
        "GET /tags" | "POST /tags" | "PATCH /tags/{id}" | "POST /tags/merge" => Listing,
        "DELETE /tags/{id}" => NoMedia("204 without a body"),
        "POST /tags/{id}/attach" | "POST /tags/{id}/detach" => Selection("/media"),
        "GET /rolls" => Listing,
        "GET /people" | "GET /people/{id}" | "GET /people/{id}/faces" | "POST /people/merge" => {
            Listing
        }
        "POST /people" => FaceById("faces"),
        "PATCH /people/{id}" => FaceById("cover_face_id"),
        "DELETE /people/{id}" => NoMedia("204 without a body"),
        "POST /people/{id}/links" | "DELETE /people/{id}/links" => {
            NoMedia("person links (contacts, albums); counts as in GET /people/{id}")
        }
        "POST /people/{id}/reference-faces" | "GET /people/contact-matches" => NoMedia(
            "device reference faces and person↔contact scores; recognition deliberately \
             keeps faces of hidden media (gallery-faces store::MEDIA_VISIBLE)",
        ),
        "GET /faces/clusters"
        | "GET /faces/suggestions"
        | "GET /faces/clusters/{id}/faces"
        | "POST /faces/clusters/{id}/assign"
        | "POST /faces/clusters/{id}/dismiss"
        | "POST /faces/clusters/{id}/restore" => Listing,
        "POST /faces/{id}/confirm"
        | "POST /faces/{id}/reject"
        | "POST /faces/{id}/assign"
        | "DELETE /faces/{id}"
        | "GET /faces/{id}/crop" => FaceById("id"),
        "GET /map/clusters" | "GET /places" | "GET /places/{id}" => Listing,
        "GET /map/config" | "GET /map/tiles/{z}/{x}/{y}" => NoMedia("map tiles and settings"),
        "GET /places/search" => Listing,
        "GET /changes" | "GET /changes/head" => Listing,
        _ => panic!("route {label} is not classified for hidden media: add it to `probe`"),
    }
}

// --- fixture ---

/// Ids of the seeded entities (identical with and without the hidden items).
#[derive(Debug, Clone, Copy)]
struct Seed {
    v: i64,
    event: i64,
    event2: i64,
    tag: i64,
    tag2: i64,
    person: i64,
    person2: i64,
    place: i64,
    /// The place H alone is at (with the hidden items only).
    h_place: Option<i64>,
}

/// Where H was taken: a place no visible item is at.
const H_LOCATION: (f64, f64) = (55.03, 82.92);
/// The name of that place in the embedded geocoder.
const H_CITY: &str = "Novosibirsk";

fn sha(n: u8) -> Sha256Digest {
    Sha256Digest([n; 32])
}

/// A library with a visible item V (event E, tag T, roll R, a place, a face of person X
/// and one in cluster [`CLUSTER`]), V2 (same content as H) and, with `hidden`, the
/// hidden item H (all of V's memberships plus an attached file and two faces) and a
/// hidden item TH in the trash.
async fn seed(app: &TestApp, hidden: bool) -> Seed {
    let root_path = app.state().config().library.roots[0].clone();
    std::fs::create_dir_all(&root_path).unwrap();
    let mut files = vec![("v.jpg", "visible"), ("v2.jpg", "hidden content")];
    if hidden {
        files.extend([
            ("h.jpg", "hidden content"),
            ("h_edited.jpg", "edited"),
            ("th.jpg", "trashed"),
        ]);
    }
    for (rel, content) in files {
        std::fs::write(root_path.join(rel), content).unwrap();
    }
    app.state()
        .db()
        .write(move |tx| -> Result<Seed, gallery_library::Error> {
            let root = ensure_root(tx, &root_path, RootKind::Library, TEST_NOW)?;
            let roll = insert_roll(tx, TEST_NOW, "web")?;
            let now = TEST_NOW;
            // A phone and its (upload) roll: H and TH come from it, so a listing by
            // origin or a device name must not tell them apart from nothing.
            tx.execute(
                "INSERT INTO users (id, username, username_key, display_name, role, \
                     webauthn_user_id, created_at, updated_at) \
                 VALUES (?1, 'phone-owner', 'phone-owner', 'Phone owner', 'editor', \
                     randomblob(16), 1, 1)",
                [PHONE_OWNER],
            )?;
            tx.execute(
                "INSERT INTO devices (id, user_id, name, platform, public_key_jwk, jkt, \
                     scopes_json, created_at) \
                 VALUES (?1, ?2, ?3, 'android', '{}', 'jkt-h', '[\"library\"]', 1)",
                gallery_db::rusqlite::params![D_H, PHONE_OWNER, format!("{SENTINEL} phone")],
            )?;
            let h_roll = insert_device_roll(
                tx,
                TEST_NOW,
                gallery_types::UserId(PHONE_OWNER),
                gallery_types::DeviceId(D_H),
            )?;
            tx.execute(
                "INSERT INTO events (name, created_at, updated_at) VALUES ('Trip', ?1, ?1), \
                 ('Other', ?1, ?1)",
                [now],
            )?;
            let event2: i64 = tx.last_insert_rowid();
            let event = event2 - 1;
            tx.execute(
                "INSERT INTO tags (name, name_key, created_at) VALUES ('Family', 'family', ?1), \
                 ('Spare', 'spare', ?1)",
                [now],
            )?;
            let tag2: i64 = tx.last_insert_rowid();
            let tag = tag2 - 1;
            tx.execute(
                "INSERT INTO persons (name, name_key, created_at, updated_at) VALUES \
                 ('Xenia', 'xenia', ?1, ?1), ('Yuri', 'yuri', ?1, ?1)",
                [now],
            )?;
            let person2: i64 = tx.last_insert_rowid();
            let person = person2 - 1;
            let geocode = |id: MediaId| {
                gallery_library::geo::places::geocode_media(
                    tx,
                    gallery_library::geo::geocoder::Geocoder::embedded(),
                    id,
                    now,
                )
            };
            let mut v = MediaFixture::new(root, "v.jpg").taken("2024-05-17T10:00:00");
            v.event = Some(gallery_types::EventId(event));
            v.roll = Some(roll);
            v.location = Some((59.94, 30.31));
            v.sha256 = Some(sha(1));
            let v = v.insert(tx, now)?;
            geocode(v)?;
            let mut v2 = MediaFixture::new(root, "v2.jpg").taken("2024-05-19T10:00:00");
            v2.sha256 = Some(sha(2));
            v2.insert(tx, now)?;
            tx.execute(
                "INSERT INTO media_tags (media_id, tag_id) VALUES (?1, ?2)",
                [v.0, tag],
            )?;
            tx.execute(
                "INSERT INTO faces (media_id, box_x, box_y, box_w, box_h, quality, person_id, \
                     state, source, created_at, updated_at) \
                 VALUES (?1, 0.1, 0.1, 0.2, 0.2, 0.5, ?2, 'confirmed', 'detector', 0, 0)",
                [v.0, person],
            )?;
            tx.execute(
                "INSERT INTO faces (media_id, box_x, box_y, box_w, box_h, quality, state, \
                     source, cluster_id, created_at, updated_at) \
                 VALUES (?1, 0.5, 0.5, 0.2, 0.2, 0.5, 'detected', 'detector', ?2, 0, 0)",
                [v.0, CLUSTER],
            )?;
            if hidden {
                tx.execute(
                    "UPDATE sqlite_sequence SET seq = ?1 WHERE name = 'media'",
                    [H - 1],
                )?;
                let mut h = MediaFixture::new(root, "h.jpg").taken("2024-05-16T10:00:00");
                h.event = Some(gallery_types::EventId(event));
                h.roll = Some(roll);
                h.location = Some(H_LOCATION);
                h.sha256 = Some(sha(2));
                h.roll = Some(h_roll);
                h.hidden = true;
                h.title = Some(SENTINEL.into());
                h.comment = Some(SENTINEL.into());
                h.rating = 5;
                h.flagged = true;
                let h = h.insert(tx, now)?;
                assert_eq!(h.0, H);
                geocode(h)?;
                let mut th = MediaFixture::new(root, "th.jpg").taken("2024-05-15T10:00:00");
                th.hidden = true;
                th.trashed_at = Some(now);
                th.title = Some(SENTINEL.into());
                th.roll = Some(h_roll);
                th.event = Some(gallery_types::EventId(event));
                assert_eq!(th.insert(tx, now)?.0, TH);
                tx.execute(
                    "INSERT INTO media_tags (media_id, tag_id) VALUES (?1, ?2), (?3, ?2)",
                    [H, tag, TH],
                )?;
                tx.execute(
                    "INSERT INTO faces (id, media_id, box_x, box_y, box_w, box_h, quality, \
                         person_id, state, source, created_at, updated_at) \
                     VALUES (?1, ?2, 0.1, 0.1, 0.2, 0.2, 0.99, ?3, 'confirmed', 'detector', 0, 0)",
                    [H_FACE, H, person],
                )?;
                tx.execute(
                    "INSERT INTO faces (id, media_id, box_x, box_y, box_w, box_h, quality, \
                         state, source, cluster_id, created_at, updated_at) \
                     VALUES (?1, ?2, 0.5, 0.5, 0.2, 0.2, 0.99, 'detected', 'detector', ?3, 0, 0)",
                    [H_FACE2, H, CLUSTER],
                )?;
                tx.execute(
                    "INSERT INTO media_files (id, media_id, role, root_id, rel_path, size, \
                         format, created_at) \
                     VALUES (?1, ?2, 'edited', ?3, 'h_edited.jpg', 6, 'jpeg', ?4)",
                    gallery_db::rusqlite::params![H_FILE, H, root, now],
                )?;
            }
            let place_of = |id: i64| {
                tx.query_row("SELECT place_id FROM media WHERE id = ?1", [id], |r| {
                    r.get::<_, Option<i64>>(0)
                })
            };
            let place = place_of(v.0)?.expect("V has a place");
            let h_place = if hidden {
                let p = place_of(H)?.expect("H has a place");
                assert_ne!(p, place, "H is at a place of its own");
                Some(p)
            } else {
                None
            };
            Ok(Seed {
                v: v.0,
                event,
                event2,
                tag,
                tag2,
                person,
                person2,
                place,
                h_place,
            })
        })
        .await
        .unwrap()
}

/// Everything stored about the hidden items, for "unchanged" checks.
async fn hidden_rows(app: &TestApp) -> String {
    app.state()
        .db()
        .read(|tx| -> Result<String, gallery_db::Error> {
            let mut out = String::new();
            for (table, column, ids) in [
                ("media", "id", [H, TH]),
                ("media_tags", "media_id", [H, TH]),
                ("faces", "media_id", [H, TH]),
                ("media_files", "media_id", [H, TH]),
                ("events", "primary_media_id", [H, TH]),
                ("persons", "cover_face_id", [H_FACE, H_FACE2]),
            ] {
                let mut stmt = tx.prepare(&format!(
                    "SELECT * FROM {table} WHERE {column} IN (?1, ?2) ORDER BY {column}"
                ))?;
                let n = stmt.column_count();
                let mut rows = stmt.query(ids)?;
                while let Some(r) = rows.next()? {
                    let cols: Vec<String> = (0..n)
                        .map(|i| format!("{:?}", r.get::<_, gallery_db::rusqlite::types::Value>(i)))
                        .collect();
                    out.push_str(&format!("{table}: {}\n", cols.join(", ")));
                }
            }
            Ok(out)
        })
        .await
        .unwrap()
}

// --- requests ---

#[derive(Debug, Clone)]
enum ReqBody {
    None,
    Json(Value),
    Bytes(&'static [u8]),
}

#[derive(Debug, Clone)]
struct Req {
    method: &'static str,
    path: String,
    body: ReqBody,
}

impl Req {
    fn new(method: &'static str, path: impl Into<String>) -> Req {
        Req {
            method,
            path: format!("/api/v1{}", path.into()),
            body: ReqBody::None,
        }
    }

    fn json(mut self, v: Value) -> Req {
        self.body = ReqBody::Json(v);
        self
    }
}

async fn call(app: &TestApp, who: &str, r: &Req) -> TestResponse {
    let mut b = browser_request(r.method, &r.path).header(PRINCIPAL, who);
    let body = match &r.body {
        ReqBody::None => Body::empty(),
        ReqBody::Json(v) => {
            b = b.header("content-type", "application/json");
            Body::from(serde_json::to_vec(v).unwrap())
        }
        ReqBody::Bytes(bytes) => {
            b = b.header("content-type", "image/jpeg");
            Body::from(*bytes)
        }
    };
    app.send(b.body(body).unwrap()).await
}

/// What a by-id or selection request addresses: the hidden items or absent ids.
#[derive(Debug, Clone, Copy)]
struct Target {
    media: i64,
    trashed: i64,
    face: i64,
}

const HIDDEN_TARGET: Target = Target {
    media: H,
    trashed: TH,
    face: H_FACE,
};
const ABSENT_TARGET: Target = Target {
    media: ABSENT,
    trashed: ABSENT_TRASHED,
    face: ABSENT_FACE,
};

fn face_box() -> Value {
    json!({"x": 0.3, "y": 0.3, "w": 0.1, "h": 0.1})
}

fn edits() -> Value {
    serde_json::to_value(gallery_types::Edits::default()).unwrap()
}

/// The request of a by-id, face or selection route naming `t`.
fn targeted(label: &str, s: &Seed, t: Target) -> Req {
    let m = t.media;
    let export = json!({"variant": "original"});
    match label {
        "GET /media/tags" => Req::new("GET", format!("/media/tags?ids={m}")),
        "GET /media/{id}" => Req::new("GET", format!("/media/{m}")),
        "PATCH /media/{id}" => Req::new("PATCH", format!("/media/{m}")).json(json!({"title": "x"})),
        "PUT /media/{id}/edits" => {
            Req::new("PUT", format!("/media/{m}/edits")).json(json!({"edits": edits()}))
        }
        "DELETE /media/{id}/edits" => Req::new("DELETE", format!("/media/{m}/edits")),
        "POST /media/{id}/edits/enhance" => Req::new("POST", format!("/media/{m}/edits/enhance")),
        "POST /media/{id}/render-preview" => {
            Req::new("POST", format!("/media/{m}/render-preview")).json(json!({"edits": edits()}))
        }
        "POST /media/{id}/versions" => Req {
            body: ReqBody::Bytes(b"not an image"),
            ..Req::new("POST", format!("/media/{m}/versions?file_name=v.jpg"))
        },
        "POST /media/{id}/duplicate" => Req::new("POST", format!("/media/{m}/duplicate")),
        "GET /media/{id}/thumb/{size}" => Req::new("GET", format!("/media/{m}/thumb/256")),
        "GET /media/{id}/preview" => Req::new("GET", format!("/media/{m}/preview")),
        "GET /media/{id}/original" => Req::new("GET", format!("/media/{m}/original")),
        "GET /media/{id}/stream" => Req::new("GET", format!("/media/{m}/stream")),
        "GET /media/{id}/files/{file_id}" => Req::new("GET", format!("/media/{m}/files/{H_FILE}")),
        "GET /media/{id}/download" => {
            Req::new("GET", format!("/media/{m}/download?variant=current"))
        }
        "POST /media/{id}/faces" => {
            Req::new("POST", format!("/media/{m}/faces")).json(json!({"box": face_box()}))
        }
        "POST /media/bulk" => Req::new("POST", "/media/bulk")
            .json(json!({"media": [m], "op": "set_rating", "args": {"rating": 2}})),
        "POST /media/trash" => Req::new("POST", "/media/trash").json(json!({"media": [m]})),
        "POST /media/restore" => {
            Req::new("POST", "/media/restore").json(json!({"media": [t.trashed]}))
        }
        "POST /media/remove" => {
            Req::new("POST", "/media/remove").json(json!({"media": [m], "delete_files": false}))
        }
        "POST /media/purge" => Req::new("POST", "/media/purge").json(json!({"media": [t.trashed]})),
        "POST /export" => {
            Req::new("POST", "/export").json(json!({"media": [m], "options": export}))
        }
        "POST /events" => Req::new("POST", "/events").json(json!({"name": "New", "media": [m]})),
        "POST /events/{id}/split" => Req::new("POST", format!("/events/{}/split", s.event))
            .json(json!({"media": [m], "name": "Split"})),
        "POST /events/{id}/primary" => {
            Req::new("POST", format!("/events/{}/primary", s.event)).json(json!({"media_id": m}))
        }
        "POST /tags/{id}/attach" => {
            Req::new("POST", format!("/tags/{}/attach", s.tag2)).json(json!({"media": [m]}))
        }
        "POST /tags/{id}/detach" => {
            Req::new("POST", format!("/tags/{}/detach", s.tag)).json(json!({"media": [m]}))
        }
        "POST /people" => {
            Req::new("POST", "/people").json(json!({"name": "New", "faces": [t.face]}))
        }
        "PATCH /people/{id}" => Req::new("PATCH", format!("/people/{}", s.person2))
            .json(json!({"cover_face_id": t.face})),
        "POST /faces/{id}/confirm" => Req::new("POST", format!("/faces/{}/confirm", t.face))
            .json(json!({"person_id": s.person2})),
        "POST /faces/{id}/reject" => Req::new("POST", format!("/faces/{}/reject", t.face)),
        "POST /faces/{id}/assign" => Req::new("POST", format!("/faces/{}/assign", t.face))
            .json(json!({"person_id": s.person2})),
        "DELETE /faces/{id}" => Req::new("DELETE", format!("/faces/{}", t.face)),
        "GET /faces/{id}/crop" => Req::new("GET", format!("/faces/{}/crop", t.face)),
        other => panic!("no targeted request for {other}"),
    }
}

/// `path?<flat example>` for a route whose query type has an example.
fn with_example_query(path: &str, r: &RouteSpec) -> Option<String> {
    let doc = r.query?;
    let Value::Object(m) = (doc.example)() else {
        return None;
    };
    let pairs: Vec<String> = m
        .iter()
        .filter_map(|(k, v)| {
            let text = match v {
                Value::String(s) => s.clone(),
                Value::Null => return None,
                other => other.to_string(),
            };
            let enc: String = text
                .bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() || b"-_.".contains(&b) {
                        (b as char).to_string()
                    } else {
                        format!("%{b:02X}")
                    }
                })
                .collect();
            Some(format!("{k}={enc}"))
        })
        .collect();
    let sep = if path.contains('?') { '&' } else { '?' };
    Some(format!("{path}{sep}{}", pairs.join("&")))
}

/// The requests a listing route is compared with.
fn listing_requests(r: &RouteSpec, s: &Seed) -> Vec<Req> {
    let label = r.label();
    let gets = |path: String, trash: bool| {
        let mut out = vec![Req::new("GET", path.clone())];
        if trash {
            let sep = if path.contains('?') { '&' } else { '?' };
            out.push(Req::new("GET", format!("{path}{sep}trash=true")));
        }
        if let Some(p) = with_example_query(&path, r) {
            out.push(Req::new("GET", p));
        }
        out
    };
    match label.as_str() {
        "GET /media" => {
            let mut out = gets("/media".into(), true);
            out.push(Req::new(
                "GET",
                format!("/media?origin=device&origin_device={D_H}"),
            ));
            out
        }
        "GET /media/buckets" => gets("/media/buckets".into(), true),
        "GET /media/folders" => gets("/media/folders".into(), true),
        "GET /media/origins" => gets("/media/origins".into(), true),
        "GET /map/clusters" => gets("/map/clusters?zoom=3".into(), true),
        "GET /duplicates" => gets("/duplicates".into(), false),
        "GET /events" => gets("/events".into(), false),
        "GET /events/{id}" => gets(format!("/events/{}", s.event), false),
        "GET /tags" => gets("/tags".into(), false),
        "GET /rolls" => gets("/rolls".into(), false),
        "GET /people" => gets("/people".into(), false),
        "GET /people/{id}" => gets(format!("/people/{}", s.person), false),
        "GET /people/{id}/faces" => gets(format!("/people/{}/faces", s.person), false),
        "GET /faces/clusters" => gets("/faces/clusters".into(), false),
        "GET /faces/suggestions" => gets("/faces/suggestions".into(), false),
        "GET /faces/clusters/{id}/faces" => gets(format!("/faces/clusters/{CLUSTER}/faces"), false),
        "GET /places" => gets("/places".into(), false),
        "GET /places/{id}" => {
            let mut out = gets(format!("/places/{}", s.place), false);
            // H's place does not exist without H; with it, it must not show either.
            out.extend(s.h_place.map(|p| Req::new("GET", format!("/places/{p}"))));
            out
        }
        "GET /places/search" => {
            let mut out = gets(format!("/places/search?q={H_CITY}"), false);
            out.push(Req::new("GET", "/places/search?q=Saint"));
            out
        }
        "GET /changes" => gets("/changes".into(), false),
        "GET /changes/head" => gets("/changes/head".into(), false),
        "PATCH /events/{id}" => {
            vec![Req::new("PATCH", format!("/events/{}", s.event)).json(json!({"comment": "c"}))]
        }
        "POST /events/merge" => vec![
            Req::new("POST", "/events/merge").json(json!({"events": [s.event2], "into": s.event})),
        ],
        "POST /tags" => vec![Req::new("POST", "/tags").json(json!({"name": "Family"}))],
        "PATCH /tags/{id}" => {
            vec![Req::new("PATCH", format!("/tags/{}", s.tag)).json(json!({"name": "Kin"}))]
        }
        "POST /tags/merge" => {
            vec![Req::new("POST", "/tags/merge").json(json!({"tags": [s.tag2], "into": s.tag}))]
        }
        "POST /people/merge" => vec![
            Req::new("POST", "/people/merge")
                .json(json!({"people": [s.person2], "into": s.person})),
        ],
        "POST /faces/clusters/{id}/assign" => vec![
            Req::new("POST", format!("/faces/clusters/{CLUSTER}/assign"))
                .json(json!({"person_id": s.person2})),
        ],
        "POST /faces/clusters/{id}/dismiss" => {
            vec![Req::new(
                "POST",
                format!("/faces/clusters/{CLUSTER}/dismiss"),
            )]
        }
        "POST /faces/clusters/{id}/restore" => vec![
            Req::new("POST", format!("/faces/clusters/{CLUSTER}/dismiss")),
            Req::new("POST", format!("/faces/clusters/{CLUSTER}/restore")),
        ],
        other => panic!("no listing requests for {other}"),
    }
}

// --- comparison ---

/// The response as comparable text: status, error code and body, with `absent` ids
/// written as the hidden ones (so "no media 900077" reads like "no media 900001").
fn comparable(r: &TestResponse, rewrite: bool) -> String {
    let mut body = String::from_utf8_lossy(&r.body).into_owned();
    if rewrite {
        body = body
            .replace(&ABSENT_FACE.to_string(), &H_FACE.to_string())
            .replace(&ABSENT_TRASHED.to_string(), &TH.to_string())
            .replace(&ABSENT.to_string(), &H.to_string());
    }
    format!("{} {body}", r.status)
}

/// JSON without the keys that legitimately differ between two libraries (positions in
/// the change log, server clock).
fn normalized(r: &TestResponse) -> String {
    fn strip(v: &mut Value) {
        match v {
            Value::Object(m) => {
                for k in ["server_time", "cursor", "seq"] {
                    m.remove(k);
                }
                m.values_mut().for_each(strip);
            }
            Value::Array(a) => a.iter_mut().for_each(strip),
            _ => {}
        }
    }
    match serde_json::from_slice::<Value>(&r.body) {
        Ok(mut v) => {
            strip(&mut v);
            format!("{} {v}", r.status)
        }
        Err(_) => format!("{} <{} bytes>", r.status, r.body.len()),
    }
}

/// Mentions of the hidden items in a response body.
fn mentions(r: &TestResponse) -> Vec<String> {
    fn walk(v: &Value, path: &str, out: &mut Vec<String>) {
        match v {
            Value::Object(m) => m
                .iter()
                .for_each(|(k, v)| walk(v, &format!("{path}.{k}"), out)),
            Value::Array(a) => a
                .iter()
                .enumerate()
                .for_each(|(i, v)| walk(v, &format!("{path}[{i}]"), out)),
            Value::Number(n)
                if [H, TH, H_FACE, H_FACE2, H_FILE]
                    .iter()
                    .any(|id| n.as_i64() == Some(*id)) =>
            {
                out.push(format!("{path} = {n}"))
            }
            Value::String(s) if s.contains(SENTINEL) => out.push(format!("{path} = {s:?}")),
            _ => {}
        }
    }
    let mut out = Vec::new();
    if let Ok(v) = serde_json::from_slice::<Value>(&r.body) {
        walk(&v, "$", &mut out);
    } else if String::from_utf8_lossy(&r.body).contains(SENTINEL) {
        out.push("body contains the sentinel".into());
    }
    out
}

/// Failures per check name.
#[derive(Default)]
struct Report {
    failures: Vec<(String, String)>,
    checked: BTreeSet<String>,
}

impl Report {
    fn check(&mut self, name: String) {
        self.checked.insert(name);
    }

    fn fail(&mut self, name: &str, why: String) {
        self.failures.push((name.to_owned(), why));
    }

    /// Fails unless every failure is allowlisted and every allowlisted check of this
    /// test (prefix) still fails.
    fn finish(self, prefix: &str) {
        let failed: BTreeSet<&str> = self.failures.iter().map(|(n, _)| n.as_str()).collect();
        let mut errors: Vec<String> = self
            .failures
            .iter()
            .filter(|(n, _)| !KNOWN_LEAKY.contains(&n.as_str()))
            .map(|(n, why)| format!("LEAK {n}: {why}"))
            .collect();
        for k in KNOWN_LEAKY.iter().filter(|k| k.starts_with(prefix)) {
            if self.checked.contains(*k) && !failed.contains(k) {
                errors.push(format!("{k} passes now: remove it from KNOWN_LEAKY"));
            }
        }
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    }
}

// --- checks ---

#[test]
fn every_route_is_classified() {
    for r in catalog::routes() {
        let p = probe(&r);
        if let Probe::Listing = p
            && r.method != catalog::HttpMethod::Get
        {
            assert!(
                matches!(r.response, SpecBody::Json(_)),
                "{}: a mutating listing probe must answer JSON",
                r.label()
            );
        }
    }
    for k in KNOWN_LEAKY {
        let label = k.split_once(':').map_or(*k, |(_, l)| l);
        assert!(
            catalog::routes().iter().any(|r| r.label() == label),
            "{k} names no route"
        );
    }
}

#[tokio::test]
async fn by_id_and_selection_routes_cannot_tell_hidden_from_absent() {
    let mut report = Report::default();
    for r in catalog::routes() {
        let label = r.label();
        if !matches!(
            probe(&r),
            Probe::ById(_) | Probe::FaceById(_) | Probe::Selection(_) | Probe::Ticket
        ) {
            continue;
        }
        let name = format!("id:{label}");
        report.check(name.clone());
        // The same library twice: one is asked about the hidden items, the other about
        // ids that do not exist.
        let (a, b) = (TestApp::new(), TestApp::new());
        let (sa, sb) = (seed(&a, true).await, seed(&b, true).await);
        let before = hidden_rows(&a).await;
        for who in NON_ADMINS {
            let (ra, rb) = if probe(&r) == Probe::Ticket {
                (
                    redeem(&a, who, HIDDEN_TARGET).await,
                    redeem(&b, who, ABSENT_TARGET).await,
                )
            } else {
                (
                    call(&a, who, &targeted(&label, &sa, HIDDEN_TARGET)).await,
                    call(&b, who, &targeted(&label, &sb, ABSENT_TARGET)).await,
                )
            };
            let (ta, tb) = (comparable(&ra, false), comparable(&rb, true));
            if ta != tb {
                report.fail(&name, format!("as {who}: hidden → {ta}\n  absent → {tb}"));
            }
        }
        let after = hidden_rows(&a).await;
        if before != after {
            report.fail(
                &name,
                format!("a non-admin changed the hidden items:\n{before}→\n{after}"),
            );
        }
        // As an admin the hidden item is there: the probe must reach it (on fresh
        // libraries, whatever the requests above did).
        let (a, b) = (TestApp::new(), TestApp::new());
        let (sa, sb) = (seed(&a, true).await, seed(&b, true).await);
        let (ra, rb) = if probe(&r) == Probe::Ticket {
            (
                redeem(&a, "admin", HIDDEN_TARGET).await,
                redeem(&b, "admin", ABSENT_TARGET).await,
            )
        } else {
            (
                call(&a, "admin", &targeted(&label, &sa, HIDDEN_TARGET)).await,
                call(&b, "admin", &targeted(&label, &sb, ABSENT_TARGET)).await,
            )
        };
        let (ta, tb) = (comparable(&ra, false), comparable(&rb, true));
        assert_ne!(
            ta, tb,
            "{label}: the probe does not reach the hidden item even as an admin"
        );
    }
    report.finish("id:");
}

/// Issues an export ticket for `t` and redeems it.
async fn redeem(app: &TestApp, who: &str, t: Target) -> TestResponse {
    let issue = Req::new("POST", "/export/tickets")
        .json(json!({"media": [t.media], "options": {"variant": "original"}}));
    let r = call(app, who, &issue).await;
    assert_eq!(r.status, StatusCode::CREATED, "{who}: {r:?}");
    let ticket: Value = r.json();
    let path = ticket["url"].as_str().unwrap().to_owned();
    let mut b = browser_request("GET", &path).header(PRINCIPAL, who);
    b = b.header("accept", "*/*");
    app.send(b.body(Body::empty()).unwrap()).await
}

#[tokio::test]
async fn listings_are_the_same_with_and_without_hidden_items() {
    let mut report = Report::default();
    for r in catalog::routes() {
        if probe(&r) != Probe::Listing {
            continue;
        }
        let label = r.label();
        let name = format!("list:{label}");
        report.check(name.clone());
        let (with, without) = (TestApp::new(), TestApp::new());
        let s = seed(&with, true).await;
        seed(&without, false).await;
        let admin = (!ROLE_AWARE.contains(&label.as_str())).then_some("admin");
        for who in NON_ADMINS.into_iter().chain(admin) {
            for req in listing_requests(&r, &s) {
                let (rw, ro) = (
                    call(&with, who, &req).await,
                    call(&without, who, &req).await,
                );
                let (tw, to) = (normalized(&rw), normalized(&ro));
                if tw != to {
                    report.fail(
                        &name,
                        format!(
                            "{} {} as {who}:\n  with hidden    → {tw}\n  without hidden → {to}",
                            req.method, req.path
                        ),
                    );
                }
                let m = mentions(&rw);
                if !m.is_empty() {
                    report.fail(
                        &name,
                        format!("{} {} as {who} mentions {m:?}", req.method, req.path),
                    );
                }
            }
        }
    }
    report.finish("list:");
}

/// Query types with the media `hidden` filter ([`HiddenFilter`]).
fn has_hidden_filter(r: &RouteSpec) -> bool {
    let Some(doc) = r.query else {
        return false;
    };
    let mut g = SchemaGenerator::default();
    let _ = (doc.schema)(&mut g);
    let defs = g.take_definitions(true);
    defs.get((doc.name)().as_ref())
        .and_then(|s| s.get("properties"))
        .and_then(|p| p.get("hidden"))
        .is_some_and(|h| h.to_string().contains("HiddenFilter"))
}

#[tokio::test]
async fn hidden_filter_and_hidden_mutations_are_admin_only() {
    let mut report = Report::default();
    let app = TestApp::new();
    let s = seed(&app, true).await;
    let mut routes = Vec::new();
    for r in catalog::routes() {
        if !has_hidden_filter(&r) {
            continue;
        }
        routes.push(r.label());
        let name = format!("hidden=:{}", r.label());
        report.check(name.clone());
        let base = match r.path {
            "/map/clusters" => "/map/clusters?zoom=3".to_owned(),
            p => p.to_owned(),
        };
        for value in ["true", "only", "false"] {
            let sep = if base.contains('?') { '&' } else { '?' };
            let req = Req::new("GET", format!("{base}{sep}hidden={value}"));
            for who in NON_ADMINS {
                let resp = call(&app, who, &req).await;
                let ok = if value == "false" {
                    resp.status == StatusCode::OK
                } else {
                    resp.status == StatusCode::FORBIDDEN
                        && resp.error_code() == ErrorCode::Forbidden
                        && resp.json::<Value>()["error"]["details"]["field"] == "hidden"
                };
                if !ok {
                    report.fail(
                        &name,
                        format!("{} as {who}: {}", req.path, comparable(&resp, false)),
                    );
                }
            }
            let resp = call(&app, "admin", &req).await;
            assert_eq!(resp.status, StatusCode::OK, "{} as admin", req.path);
        }
    }
    assert_eq!(
        routes,
        [
            "GET /media",
            "GET /media/buckets",
            "GET /media/folders",
            "GET /media/origins",
            "GET /map/clusters"
        ],
        "routes with the media hidden filter"
    );

    // PATCH {hidden} and the bulk `set_hidden`: refused to editors (viewers lack the
    // role anyway), before anything is read.
    let name = "hidden=:PATCH /media/{id}".to_owned();
    report.check(name.clone());
    for (who, target) in [
        ("editor", s.v),
        ("device:library@editor", s.v),
        ("editor", ABSENT),
    ] {
        for hidden in [true, false] {
            let req = Req::new("PATCH", format!("/media/{target}")).json(json!({"hidden": hidden}));
            let resp = call(&app, who, &req).await;
            if resp.status != StatusCode::FORBIDDEN
                || resp.json::<Value>()["error"]["details"]["field"] != "hidden"
            {
                report.fail(
                    &name,
                    format!("{who} {target} {hidden}: {}", comparable(&resp, false)),
                );
            }
        }
    }
    let name = "hidden=:POST /media/bulk".to_owned();
    report.check(name.clone());
    for who in ["editor", "device:library@editor"] {
        for hidden in [true, false] {
            let req = Req::new("POST", "/media/bulk")
                .json(json!({"media": [s.v, H], "op": "set_hidden", "args": {"hidden": hidden}}));
            let resp = call(&app, who, &req).await;
            if resp.status != StatusCode::FORBIDDEN
                || resp.json::<Value>()["error"]["details"]["field"] != "op"
            {
                report.fail(
                    &name,
                    format!("{who} {hidden}: {}", comparable(&resp, false)),
                );
            }
        }
    }
    if !report
        .failures
        .iter()
        .any(|(n, _)| n.contains("PATCH") || n.contains("bulk"))
    {
        assert!(!is_hidden(&app, s.v).await, "a refused request hid V");
        assert!(is_hidden(&app, H).await, "a refused request unhid H");
    }
    // Admins may (on a fresh library, whatever the requests above did).
    let app = TestApp::new();
    let s = seed(&app, true).await;
    let req = Req::new("PATCH", format!("/media/{}", s.v)).json(json!({"hidden": true}));
    let resp = call(&app, "admin", &req).await;
    assert_eq!(resp.status, StatusCode::OK, "{resp:?}");
    assert!(is_hidden(&app, s.v).await);
    let req = Req::new("POST", "/media/bulk")
        .json(json!({"media": [s.v, H], "op": "set_hidden", "args": {"hidden": false}}));
    let resp = call(&app, "admin", &req).await;
    assert_eq!(resp.status, StatusCode::OK, "{resp:?}");
    assert_eq!(resp.json::<Value>()["affected"], 2);
    assert!(!is_hidden(&app, s.v).await && !is_hidden(&app, H).await);
    report.finish("hidden=:");
}

async fn is_hidden(app: &TestApp, id: i64) -> bool {
    app.state()
        .db()
        .read(move |tx| {
            tx.query_row("SELECT hidden FROM media WHERE id = ?1", [id], |r| {
                r.get::<_, bool>(0)
            })
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap()
}

/// The change feed as `who` sees it since `since`: `(entity, id, op)` and the cursor.
async fn feed(app: &TestApp, who: &str, since: i64) -> (Feed, i64) {
    let v = call(
        app,
        who,
        &Req::new("GET", format!("/changes?since={since}&limit=500")),
    )
    .await
    .json::<Value>();
    let items = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["entity"].as_str().unwrap().to_owned(),
                c["id"].as_i64().unwrap(),
                c["op"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    (items, v["cursor"].as_i64().unwrap())
}

type Feed = Vec<(String, i64, String)>;

/// One phase of the change-feed check: what an admin sees since `since` must satisfy
/// `admin`, what everybody else sees must be exactly `expected`, at the same cursor.
async fn check_phase(
    app: &TestApp,
    report: &mut Report,
    phase: &str,
    since: i64,
    expected: Feed,
    admin: impl Fn(&Feed) -> bool,
) {
    let name = "changes:GET /changes";
    let (all, end) = feed(app, "admin", since).await;
    assert!(admin(&all), "{phase}: admin feed {all:?}");
    for who in NON_ADMINS {
        let (items, cursor) = feed(app, who, since).await;
        if items != expected {
            report.fail(
                name,
                format!("{phase} as {who}: {items:?}, expected {expected:?}"),
            );
        }
        if cursor != end {
            report.fail(
                name,
                format!("{phase} as {who}: cursor {cursor}, the admin's {end}"),
            );
        }
    }
}

/// Entity kinds and operations of a feed, ids aside.
fn shape(items: &Feed) -> Vec<(String, String)> {
    let mut v: Vec<_> = items
        .iter()
        .map(|(e, _, op)| (e.clone(), op.clone()))
        .collect();
    v.sort();
    v
}

async fn faces_of(app: &TestApp, media: i64) -> Vec<i64> {
    app.state()
        .db()
        .read(move |tx| {
            let mut stmt = tx.prepare("SELECT id FROM faces WHERE media_id = ?1 ORDER BY id")?;
            let ids = stmt
                .query_map([media], |r| r.get(0))?
                .collect::<Result<Vec<i64>, _>>()?;
            Ok::<_, gallery_db::Error>(ids)
        })
        .await
        .unwrap()
}

/// Adds a visible item in `event` with two faces.
async fn add_item(app: &TestApp, rel: &'static str, event: i64) -> i64 {
    let root = app.state().config().library.roots[0].clone();
    app.state()
        .db()
        .write(move |tx| -> Result<i64, gallery_library::Error> {
            let root = ensure_root(tx, &root, RootKind::Library, TEST_NOW)?;
            let mut f = MediaFixture::new(root, rel);
            f.event = Some(gallery_types::EventId(event));
            let w = f.insert(tx, TEST_NOW)?.0;
            tx.execute(
                "INSERT INTO faces (media_id, box_x, box_y, box_w, box_h, state, source, \
                     created_at, updated_at) \
                 VALUES (?1, 0.1, 0.1, 0.2, 0.2, 'detected', 'detector', 0, 0), \
                        (?1, 0.5, 0.5, 0.2, 0.2, 'detected', 'detector', 0, 0)",
                [w],
            )?;
            Ok(w)
        })
        .await
        .unwrap()
}

/// Entity kinds and operations of a feed in order, ids aside.
fn sequence(items: &Feed) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(e, _, op)| (e.clone(), op.clone()))
        .collect()
}

async fn admin_ok(app: &TestApp, req: Req) {
    let resp = call(app, "admin", &req).await;
    assert!(
        resp.status.is_success(),
        "{} {}: {resp:?}",
        req.method,
        req.path
    );
}

#[tokio::test]
async fn the_change_feed_tells_non_admins_nothing_about_hidden_items() {
    let mut report = Report::default();
    let name = "changes:GET /changes".to_owned();
    report.check(name.clone());
    let app = TestApp::new();
    let s = seed(&app, true).await;
    let head = || async {
        call(&app, "admin", &Req::new("GET", "/changes/head"))
            .await
            .json::<Value>()["cursor"]
            .as_i64()
            .unwrap()
    };
    let m = |id: i64, op: &str| ("media".to_owned(), id, op.to_owned());
    let has = |all: &Feed, entity: &str| all.iter().any(|c| c.0 == entity);

    // A: a hidden item is added and removed again: nothing at all.
    let since = head().await;
    let root = app.state().config().library.roots[0].clone();
    let late = app
        .state()
        .db()
        .write(move |tx| {
            let root = ensure_root(tx, &root, RootKind::Library, TEST_NOW)?;
            let mut f = MediaFixture::new(root, "late.jpg");
            f.hidden = true;
            f.kind = MediaKind::Photo;
            f.insert(tx, TEST_NOW)
        })
        .await
        .unwrap()
        .0;
    admin_ok(
        &app,
        Req::new("POST", "/media/remove").json(json!({"media": [late], "delete_files": false})),
    )
    .await;
    check_phase(
        &app,
        &mut report,
        "hidden insert + delete",
        since,
        vec![],
        |all| all.contains(&m(late, "insert")) && all.contains(&m(late, "delete")),
    )
    .await;
    // Page by page, a page of dropped rows still advances the cursor.
    let end = head().await;
    let (items, cursor) = feed(&app, "viewer", end - 1).await;
    if !items.is_empty() || cursor != end {
        report.fail(
            &name,
            format!("dropped tail page: {items:?} at {cursor}, not {end}"),
        );
    }

    // B: H is edited, moved to another event, its face assigned, its location set to a
    // new place: nothing, not even the events, the person or the place.
    let since = head().await;
    admin_ok(
        &app,
        Req::new("PATCH", format!("/media/{H}")).json(json!({"rating": 1})),
    )
    .await;
    admin_ok(
        &app,
        Req::new("POST", "/media/bulk")
            .json(json!({"media": [H], "op": "set_event", "args": {"event": s.event2}})),
    )
    .await;
    admin_ok(
        &app,
        Req::new("POST", format!("/faces/{H_FACE2}/assign")).json(json!({"person_id": s.person2})),
    )
    .await;
    admin_ok(
        &app,
        Req::new("PATCH", format!("/media/{H}"))
            .json(json!({"location": {"lat": 54.98, "lon": 73.37}})),
    )
    .await;
    check_phase(
        &app,
        &mut report,
        "hidden item edited",
        since,
        vec![],
        |all| {
            ["media", "event", "face", "person", "place"]
                .iter()
                .all(|e| has(all, e))
        },
    )
    .await;

    // C: V is hidden: for everybody else exactly what a deletion looks like — the media
    // delete, its faces' deletes and an update of its event.
    let since = head().await;
    admin_ok(
        &app,
        Req::new("PATCH", format!("/media/{}", s.v)).json(json!({"hidden": true})),
    )
    .await;
    let v_faces = faces_of(&app, s.v).await;
    // Faces first, then the item, then its event: the order of a deletion.
    let mut expected: Feed = v_faces
        .iter()
        .map(|f| ("face".to_owned(), *f, "delete".to_owned()))
        .collect();
    expected.push(m(s.v, "delete"));
    expected.push(("event".to_owned(), s.event, "update".to_owned()));
    check_phase(
        &app,
        &mut report,
        "visible item hidden",
        since,
        expected,
        |all| all.contains(&m(s.v, "update")),
    )
    .await;
    let hidden_shape = shape(&feed(&app, "viewer", since).await.0);

    // C': a visible item of the same shape (same event, two faces) is really removed:
    // the feed must look the same, ids aside.
    let w = add_item(&app, "w.jpg", s.event).await;
    let since = head().await;
    admin_ok(
        &app,
        Req::new("POST", "/media/remove").json(json!({"media": [w], "delete_files": false})),
    )
    .await;
    let deleted_shape = shape(&feed(&app, "viewer", since).await.0);
    if deleted_shape != hidden_shape {
        report.fail(
            &name,
            format!("hiding reads {hidden_shape:?}, a deletion {deleted_shape:?}"),
        );
    }

    // D: H is unhidden: for everybody else what a new item looks like — the media
    // insert, its faces' inserts and an update of its event.
    let since = head().await;
    admin_ok(
        &app,
        Req::new("PATCH", format!("/media/{H}")).json(json!({"hidden": false})),
    )
    .await;
    let mut expected: Feed = [H_FACE, H_FACE2]
        .iter()
        .map(|f| ("face".to_owned(), *f, "insert".to_owned()))
        .collect();
    expected.push(m(H, "insert"));
    expected.push(("event".to_owned(), s.event2, "update".to_owned()));
    // H is the only visible item at its place, in its division and (V being hidden) in
    // its country now: they become listed, i.e. appear as inserts.
    let chain: Vec<i64> = app
        .state()
        .db()
        .read(|tx| {
            tx.query_row(
                "SELECT m.place_id, g.admin1_id, g.country_id FROM media m \
                 LEFT JOIN geo_places g ON g.place_id = m.place_id WHERE m.id = ?1",
                [H],
                |r| {
                    Ok([r.get::<_, Option<i64>>(0)?, r.get(1)?, r.get(2)?]
                        .into_iter()
                        .flatten()
                        .collect())
                },
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(chain.len(), 3, "{chain:?}");
    expected.extend(
        chain
            .iter()
            .map(|p| ("place".to_owned(), *p, "insert".to_owned())),
    );
    check_phase(
        &app,
        &mut report,
        "hidden item unhidden",
        since,
        expected,
        |all| all.contains(&m(H, "update")),
    )
    .await;

    // E: hiding several items at once reads, entry by entry and in order, like
    // deleting as many items of the same shape — in one event and across two.
    for (label, events) in [
        ("one event", [s.event, s.event]),
        ("two events", [s.event, s.event2]),
    ] {
        let names: [&'static str; 4] = if events[0] == events[1] {
            ["g1.jpg", "g2.jpg", "d1.jpg", "d2.jpg"]
        } else {
            ["g3.jpg", "g4.jpg", "d3.jpg", "d4.jpg"]
        };
        let g = [
            add_item(&app, names[0], events[0]).await,
            add_item(&app, names[1], events[1]).await,
        ];
        let d = [
            add_item(&app, names[2], events[0]).await,
            add_item(&app, names[3], events[1]).await,
        ];
        let since = head().await;
        admin_ok(
            &app,
            Req::new("POST", "/media/bulk")
                .json(json!({"media": g, "op": "set_hidden", "args": {"hidden": true}})),
        )
        .await;
        let hidden = sequence(&feed(&app, "viewer", since).await.0);
        let since = head().await;
        admin_ok(
            &app,
            Req::new("POST", "/media/remove").json(json!({"media": d, "delete_files": false})),
        )
        .await;
        let deleted = sequence(&feed(&app, "viewer", since).await.0);
        if hidden != deleted || hidden.is_empty() {
            report.fail(
                &name,
                format!("bulk hide ({label}) reads {hidden:?}, a bulk deletion {deleted:?}"),
            );
        }
    }

    // F: one bulk move takes a visible item out of E and a hidden one out of E2: E's
    // update is public, E2's is not (only hidden media left it).
    let p = add_item(&app, "p.jpg", s.event).await;
    let q = add_item(&app, "q.jpg", s.event2).await;
    admin_ok(
        &app,
        Req::new("PATCH", format!("/media/{q}")).json(json!({"hidden": true})),
    )
    .await;
    let created = call(
        &app,
        "admin",
        &Req::new("POST", "/events").json(json!({"name": "Dest", "media": []})),
    )
    .await
    .json::<Value>();
    let dest = created["id"].as_i64().unwrap();
    let since = head().await;
    admin_ok(
        &app,
        Req::new("POST", "/media/bulk")
            .json(json!({"media": [p, q], "op": "set_event", "args": {"event": dest}})),
    )
    .await;
    check_phase(
        &app,
        &mut report,
        "visible and hidden moved out of two events",
        since,
        vec![
            m(p, "update"),
            ("event".to_owned(), s.event, "update".to_owned()),
            ("event".to_owned(), dest, "update".to_owned()),
        ],
        |all| all.contains(&("event".to_owned(), s.event2, "update".to_owned())),
    )
    .await;
    report.finish("changes:");
}
