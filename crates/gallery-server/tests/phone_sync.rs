//! Protocol conformance over the in-process server with real authentication and the
//! real media worker: an in-process phone client pairs, gets a token, uploads (one
//! full-size `PATCH` per resource, as the iOS upload extension does, with its extra
//! headers), sends sync deltas, re-keys and revokes itself (`docs/PROTOCOL.md` §3–7),
//! plus the device-scope negative cases.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use axum::body::Body;
use axum::http::Request;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use common::{Browser, Device, setup_password_admin};
use gallery_media::fixtures::{self, ExifSpec, VideoKind};
use gallery_server::config::Config;
use gallery_server::testing::{TEST_ORIGIN, TestApp, TestResponse};
use gallery_types::api::ErrorCode;

const PASSWORD: &str = "correct horse battery staple";

fn app_with(adjust: impl FnOnce(&mut Config)) -> TestApp {
    TestApp::with_config(|c| {
        c.dev.insecure_stub_auth = false;
        c.workers.media_worker_program = Some(env!("CARGO_BIN_EXE_gallery").into());
        c.uploads.min_free_mb = 0;
        adjust(c);
    })
}

fn body(r: &TestResponse) -> String {
    String::from_utf8_lossy(&r.body).into_owned()
}

fn sha(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn photo(seed: u8) -> Vec<u8> {
    let mut img = fixtures::quadrants(96, 64);
    for y in 0..16 {
        for x in 0..16 {
            img.get_pixel_mut(x, y).0 = [seed, seed.wrapping_mul(7), 255 - seed];
        }
    }
    fixtures::jpeg_with_exif(&img, &ExifSpec::default())
}

/// A paired phone.
struct Phone {
    dev: Device,
    id: i64,
}

impl Phone {
    /// One API call, retried once after `use_dpop_nonce` (as clients do).
    async fn call(
        &mut self,
        app: &TestApp,
        method: &str,
        path: &str,
        b: Option<&Value>,
    ) -> TestResponse {
        let r = self.dev.send(app, method, path, b).await;
        if r.status == 401 && r.error_code() == ErrorCode::UseDpopNonce {
            return self.dev.send(app, method, path, b).await;
        }
        r
    }

    /// A DPoP call with a raw body (reference faces).
    async fn call_bytes(
        &mut self,
        app: &TestApp,
        path: &str,
        ct: &str,
        data: &[u8],
    ) -> TestResponse {
        for _ in 0..2 {
            let proof = self.dev.proof(app, "POST", path);
            let mut b = Request::builder()
                .method("POST")
                .uri(path)
                .header("dpop", proof)
                .header("content-type", ct);
            if let Some(t) = &self.dev.token {
                b = b.header("authorization", format!("DPoP {t}"));
            }
            let r = app.send(b.body(Body::from(data.to_vec())).unwrap()).await;
            if let Some(n) = r.header("dpop-nonce") {
                self.dev.nonce = Some(n.to_owned());
            }
            if !(r.status == 401 && r.error_code() == ErrorCode::UseDpopNonce) {
                return r;
            }
        }
        panic!("nonce retry failed");
    }

    /// `POST /uploads` and, for `201`, one full-size `PATCH` (extension-style
    /// headers) and `finish`. Returns `(state, media_id)`.
    async fn upload(
        &mut self,
        app: &TestApp,
        data: &[u8],
        name: &str,
        meta: Value,
    ) -> (String, i64) {
        let req = json!({"sha256": sha(data), "size": data.len(), "file_name": name, "client_meta": meta});
        let r = self.call(app, "POST", "/api/v1/uploads", Some(&req)).await;
        let v: Value = r.json();
        if r.status == 200 {
            assert_eq!(v["state"], "known", "{}", body(&r));
            return ("known".into(), v["media_id"].as_i64().unwrap());
        }
        assert_eq!(r.status, 201, "{}", body(&r));
        let id = v["id"].as_i64().unwrap();
        let token = r.header("upload-token").unwrap().to_owned();
        // The iOS extension probes for the resumable-upload draft first.
        let probe = app
            .send(
                Request::builder()
                    .method("OPTIONS")
                    .uri(format!("/api/v1/uploads/{id}"))
                    .header("upload-token", &token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(probe.status, 501, "{}", body(&probe));
        let r = app
            .send(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/api/v1/uploads/{id}"))
                    .header("upload-token", &token)
                    .header("upload-offset", "0")
                    .header("content-type", "application/offset+octet-stream")
                    .header("upload-complete", "?1")
                    .header("upload-draft-interop-version", "6")
                    .header("x-gallery-job", "7")
                    .body(Body::from(data.to_vec()))
                    .unwrap(),
            )
            .await;
        assert_eq!(r.status, 204, "{}", body(&r));
        assert_eq!(
            r.header("upload-offset"),
            Some(data.len().to_string().as_str())
        );
        let r = app
            .send(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/uploads/{id}/finish"))
                    .header("upload-token", &token)
                    .header("x-gallery-job", "7")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(r.status, 200, "{}", body(&r));
        let v: Value = r.json();
        (
            v["state"].as_str().unwrap().to_owned(),
            v["media_id"].as_i64().unwrap(),
        )
    }

    async fn sync(&mut self, app: &TestApp, req: Value) -> Value {
        let r = self
            .call(app, "POST", "/api/v1/sync/assets", Some(&req))
            .await;
        assert_eq!(r.status, 200, "{}", body(&r));
        r.json()
    }
}

async fn pair(app: &TestApp, admin: &mut Browser<'_>, scopes: Option<&[&str]>) -> Phone {
    let req = match scopes {
        Some(s) => json!({ "scopes": s }),
        None => json!({}),
    };
    let r = admin.post("/api/v1/account/devices/pairing", &req).await;
    assert_eq!(r.status, 201, "{}", body(&r));
    let code = r.json::<Value>()["code"].as_str().unwrap().to_owned();
    let mut dev = Device::new();
    let req =
        json!({"code": code, "name": "phone", "platform": "ios", "public_key_jwk": dev.jwk()});
    let mut r = dev
        .send(app, "POST", "/api/v1/devices/pair", Some(&req))
        .await;
    if r.error_code() == ErrorCode::UseDpopNonce {
        r = dev
            .send(app, "POST", "/api/v1/devices/pair", Some(&req))
            .await;
    }
    assert_eq!(r.status, 201, "{}", body(&r));
    let v: Value = r.json();
    dev.token = Some(v["token"]["access_token"].as_str().unwrap().to_owned());
    Phone {
        dev,
        id: v["device_id"].as_i64().unwrap(),
    }
}

async fn detail(admin: &mut Browser<'_>, id: i64) -> Value {
    let r = admin.get(&format!("/api/v1/media/{id}")).await;
    assert_eq!(r.status, 200, "{}", body(&r));
    r.json()
}

fn tag_paths(d: &Value) -> Vec<String> {
    let mut v: Vec<String> = d["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["path"].as_str().unwrap().to_owned())
        .collect();
    v.sort();
    v
}

fn current_role(d: &Value) -> Option<String> {
    d["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["current"] == true)
        .map(|f| f["role"].as_str().unwrap().to_owned())
}

fn outcomes(v: &Value) -> Vec<String> {
    v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["outcome"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn phone_protocol_end_to_end() {
    let app = app_with(|c| {
        c.sync.propagate_deletions = true;
        c.sync.max_deletions_per_call = 1;
    });
    let (mut admin, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let mut a = pair(&app, &mut admin, Some(&["upload", "sync", "people"])).await;
    let mut b = pair(&app, &mut admin, None).await;
    let mut up_only = pair(&app, &mut admin, Some(&["upload"])).await;

    // --- state ---
    let r = a.call(&app, "GET", "/api/v1/sync/state", None).await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let st: Value = r.json();
    assert_eq!(st["device_id"], a.id);
    assert_eq!(st["cursor"], Value::Null);
    assert_eq!(st["rules"]["album_tag_root"], "Albums");
    assert_eq!(st["rules"]["album_mapping"], "tag");
    assert_eq!(st["rules"]["propagate_deletions"], true);
    let r = up_only.call(&app, "GET", "/api/v1/sync/state", None).await;
    assert_eq!(r.error_code(), ErrorCode::ScopeMissing, "{}", body(&r));
    let r = up_only
        .call(
            &app,
            "POST",
            "/api/v1/sync/assets",
            Some(&json!({"assets": []})),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::ScopeMissing, "{}", body(&r));

    // --- multi-resource upload: original, then an in-place edit ---
    let orig = photo(10);
    let (state, m1) = a
        .upload(
            &app,
            &orig,
            "IMG_1.JPG",
            json!({"platform": "ios", "local_id": "L1", "albums": ["Дача"], "favorite": true}),
        )
        .await;
    assert_eq!(state, "imported");
    let (_, m1e) = a
        .upload(
            &app,
            &photo(11),
            "IMG_1_edit.JPG",
            json!({"platform": "ios", "local_id": "L1", "resource_role": "edited"}),
        )
        .await;
    assert_eq!(m1e, m1, "the edit joins its original");
    let d = detail(&mut admin, m1).await;
    assert_eq!(tag_paths(&d), vec!["Albums/Дача"]);
    assert_eq!(d["rating"], 5);
    assert_eq!(current_role(&d).as_deref(), Some("edited"));

    // --- Live Photo paired by live_photo_id across local ids ---
    let tmp = tempfile::tempdir().unwrap();
    let mov_path = tmp.path().join("live.mov");
    fixtures::video_file(VideoKind::Mov, 64, 48, &mov_path);
    let mov = std::fs::read(&mov_path).unwrap();
    let (_, p) = a
        .upload(
            &app,
            &photo(20),
            "IMG_2.HEIC.jpg",
            json!({"local_id": "P-photo", "live_photo_id": "LP-1"}),
        )
        .await;
    let (_, pm) = a
        .upload(
            &app,
            &mov,
            "IMG_2.MOV",
            json!({"local_id": "P-movie", "resource_role": "live_movie", "live_photo_id": "LP-1"}),
        )
        .await;
    assert_eq!(pm, p, "movie paired with its photo");
    let d = detail(&mut admin, p).await;
    assert_eq!(d["live"], true, "{d}");

    // --- known content: device B links A's photo, its client_meta applies ---
    let (state, mk) = b
        .upload(
            &app,
            &orig,
            "dup.jpg",
            json!({"local_id": "B1", "albums": ["Kids"]}),
        )
        .await;
    assert_eq!(state, "known");
    assert_ne!(
        mk, m1,
        "a linker never learns the media id of an item it did not create"
    );
    assert_eq!(
        tag_paths(&detail(&mut admin, m1).await),
        vec!["Albums/Kids", "Albums/Дача"]
    );

    // --- the web UI attaches a tag in the album subtree ---
    let r = admin
        .post("/api/v1/tags", &json!({"path": "Albums/Web"}))
        .await;
    assert!(r.status == 201 || r.status == 200, "{}", body(&r));
    let web_tag = r.json::<Value>()["id"].as_i64().unwrap();
    let r = admin
        .post(
            &format!("/api/v1/tags/{web_tag}/attach"),
            &json!({"media": [m1]}),
        )
        .await;
    assert!(r.status.is_success(), "{}", body(&r));

    // --- deltas from A ---
    let v = a
        .sync(
            &app,
            json!({"cursor": "ptok:1", "assets": [
                {"local_id": "L1", "favorite": false, "albums": ["Web"], "edited": false},
                {"local_id": "nope", "hidden": true}
            ]}),
        )
        .await;
    assert_eq!(outcomes(&v), vec!["applied", "not_linked"]);
    assert_eq!(v["cursor"], "ptok:1");
    let d = detail(&mut admin, m1).await;
    assert_eq!(d["rating"], 0, "the link's own favourite undone");
    assert_eq!(
        current_role(&d).as_deref(),
        Some("master"),
        "reverted: the original renders"
    );
    assert_eq!(
        tag_paths(&d),
        vec!["Albums/Kids", "Albums/Web"],
        "A's Дача detached; B's Kids and the web's tag kept"
    );
    // A leaves Web: the web-attached tag is never detached by a phone.
    let v = a
        .sync(&app, json!({"assets": [{"local_id": "L1", "albums": []}]}))
        .await;
    assert_eq!(outcomes(&v), vec!["applied"]);
    assert_eq!(v["cursor"], "ptok:1", "absent cursor keeps the stored one");
    assert_eq!(
        tag_paths(&detail(&mut admin, m1).await),
        vec!["Albums/Kids", "Albums/Web"]
    );
    // Idempotent repeat.
    let v = a
        .sync(&app, json!({"assets": [{"local_id": "L1", "albums": []}]}))
        .await;
    assert_eq!(outcomes(&v), vec!["unchanged"]);

    // --- device B cannot touch A's assets ---
    let v = b
        .sync(
            &app,
            json!({"assets": [
                {"local_id": "L1", "hidden": true},
                {"local_id": "stolen", "replaces_local_id": "P-photo", "deleted": true}
            ]}),
        )
        .await;
    assert_eq!(outcomes(&v), vec!["not_linked", "not_linked"]);
    let d = detail(&mut admin, p).await;
    assert_eq!(d["hidden"], false);
    assert_eq!(d["trashed_at"], Value::Null);

    // --- deletions: cap 1 per call; known content is never trashed by a linker ---
    let (_, m3) = a
        .upload(&app, &photo(30), "IMG_3.JPG", json!({"local_id": "L3"}))
        .await;
    let v = a
        .sync(
            &app,
            json!({"cursor": "ptok:2", "assets": [
                {"local_id": "L3", "deleted": true},
                {"local_id": "P-photo", "deleted": true}
            ]}),
        )
        .await;
    assert_eq!(outcomes(&v), vec!["applied", "rejected"]);
    assert_eq!(v["results"][1]["reason"], "delete_cap_exceeded");
    assert_eq!(
        v["cursor"], "ptok:1",
        "a call with rejected items keeps the old cursor"
    );
    assert!(detail(&mut admin, m3).await["trashed_at"].is_string());
    assert_eq!(detail(&mut admin, p).await["trashed_at"], Value::Null);
    let v = b
        .sync(
            &app,
            json!({"assets": [{"local_id": "B1", "deleted": true}]}),
        )
        .await;
    assert_eq!(outcomes(&v), vec!["ignored"], "B only linked known content");
    assert_eq!(detail(&mut admin, m1).await["trashed_at"], Value::Null);

    // --- re-key (MediaStore rebuild) ---
    let v = a
        .sync(
            &app,
            json!({"assets": [{"local_id": "L1-new", "replaces_local_id": "L1", "hidden": true}]}),
        )
        .await;
    assert_eq!(outcomes(&v), vec!["applied"]);
    assert_eq!(v["results"][0]["media_id"], m1);
    assert_eq!(detail(&mut admin, m1).await["hidden"], true);
    let v = a
        .sync(
            &app,
            json!({"assets": [{"local_id": "L1", "hidden": false}]}),
        )
        .await;
    assert_eq!(outcomes(&v), vec!["not_linked"]);

    // --- people scope ---
    let r = a.call(&app, "GET", "/api/v1/people", None).await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let r = b.call(&app, "GET", "/api/v1/people", None).await;
    assert_eq!(r.error_code(), ErrorCode::ScopeMissing);
    let r = a.call(&app, "GET", "/api/v1/media", None).await;
    assert_eq!(
        r.error_code(),
        ErrorCode::ScopeMissing,
        "people does not read the library"
    );
    let r = admin.post("/api/v1/people", &json!({"name": "Маша"})).await;
    assert_eq!(r.status, 201, "{}", body(&r));
    let person = r.json::<Value>()["id"].as_i64().unwrap();
    let r = a
        .call(
            &app,
            "POST",
            &format!("/api/v1/people/{person}/links"),
            Some(&json!({"source": "contact", "external_id": "C-1", "device_id": b.id, "label": "Маша"})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let links = r.json::<Value>()["links"].clone();
    assert_eq!(links.as_array().unwrap().len(), 1);
    assert_eq!(
        links[0]["device_id"], a.id,
        "a device's link is always its own"
    );
    let r = a
        .call(
            &app,
            "POST",
            &format!("/api/v1/people/{person}/links"),
            Some(&json!({"source": "apple", "external_id": "X"})),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::Forbidden);
    let face = photo(40);
    let path = format!("/api/v1/people/{person}/reference-faces?source=contact&external_id=C-1");
    let r = a.call_bytes(&app, &path, "image/jpeg", &face).await;
    assert_eq!(r.status, 201, "{}", body(&r));
    assert!(r.json::<Value>()["face_id"].is_i64());
    let r = a.call_bytes(&app, &path, "image/jpeg", b"not a jpeg").await;
    assert_eq!(r.error_code(), ErrorCode::UnsupportedFormat);
    let r = a
        .call(&app, "GET", "/api/v1/people/contact-matches", None)
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    assert_eq!(r.json::<Value>()["items"], json!([]));
    let r = a
        .call(
            &app,
            "DELETE",
            &format!("/api/v1/people/{person}/links?source=contact&external_id=C-1"),
            None,
        )
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));

    // --- self-revocation ---
    let r = a.call(&app, "DELETE", "/api/v1/devices/self", None).await;
    assert_eq!(r.status, 204, "{}", body(&r));
    let r = a.call(&app, "GET", "/api/v1/sync/state", None).await;
    assert_eq!(r.error_code(), ErrorCode::InvalidToken, "{}", body(&r));
    a.dev.token = None;
    let r = a
        .call(&app, "POST", "/api/v1/devices/token", Some(&json!({})))
        .await;
    assert_eq!(r.error_code(), ErrorCode::DeviceRevoked, "{}", body(&r));
    let audit: Value = admin.get("/api/v1/admin/audit").await.json();
    assert!(
        audit["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["action"] == "device_revoked" && e["target"] == format!("device:{}", a.id)),
        "{audit}"
    );
    let r = admin.get("/api/v1/account/devices").await;
    assert!(r.status.is_success());
    let _ = TEST_ORIGIN;
}

/// Fields of a media detail that a device without authority must never change.
fn item_fields(d: &Value) -> Value {
    json!({
        "hidden": d["hidden"], "rating": d["rating"], "flagged": d["flagged"],
        "taken_at": d["taken_at"], "location": d["location"], "edits_rev": d["edits_rev"],
        "event_id": d["event_id"], "current": current_role(d), "files": d["files"].as_array().map(Vec::len),
    })
}

/// DESIGN.md §10 "Device scope": a device has full sync authority only over items its
/// own import created. On content it merely linked as `known`/`duplicate` it manages
/// only what its link owns (album-tag claims, its favourite and picked-frame
/// assertions); every other field is refused per item (`rejected`, `not_owner`), and
/// no answer discloses the item's media id.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn known_links_only_manage_what_the_link_owns() {
    let app = app_with(|c| c.sync.propagate_deletions = true);
    let (mut admin, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let mut a = pair(&app, &mut admin, None).await;
    let mut b = pair(&app, &mut admin, None).await;

    let orig = photo(70);
    let (state, m) = a
        .upload(&app, &orig, "IMG_70.JPG", json!({"local_id": "A70"}))
        .await;
    assert_eq!(state, "imported");
    let before = item_fields(&detail(&mut admin, m).await);

    // --- check: the creator sees its media id, a stranger only "known" ---
    let probe = json!({"items": [{"sha256": sha(&orig), "size": orig.len()}]});
    let r = a
        .call(&app, "POST", "/api/v1/uploads/check", Some(&probe))
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let item = &r.json::<Value>()["items"][0];
    assert_eq!(item["status"], "known");
    assert_eq!(item["media_id"], m);
    let r = b
        .call(&app, "POST", "/api/v1/uploads/check", Some(&probe))
        .await;
    let item = r.json::<Value>()["items"][0].clone();
    assert_eq!(item["status"], "known");
    assert_eq!(item["ignored"], false);
    assert!(item.get("media_id").is_none(), "{item}");
    // The browser (library reader) still gets the id.
    let r = admin.post("/api/v1/uploads/check", &probe).await;
    assert_eq!(r.json::<Value>()["items"][0]["media_id"], m);

    // --- POST /uploads known: an opaque per-link handle, stable, never the id; the
    // link's client_meta applies only where the link owns the value ---
    let meta = json!({"local_id": "B70", "albums": ["Trip"], "favorite": true,
                      "hidden": true, "burst_id": "BURST-1", "burst_picked": true});
    let (state, h1) = b.upload(&app, &orig, "dup.jpg", meta.clone()).await;
    assert_eq!(state, "known");
    assert_ne!(h1, m);
    let (_, h2) = b.upload(&app, &orig, "dup.jpg", meta).await;
    assert_eq!(h1, h2, "the handle is stable per link");
    let d = detail(&mut admin, m).await;
    assert_eq!(
        d["hidden"], false,
        "a link cannot hide an item it did not create"
    );
    assert_eq!(d["rating"], 5, "its favourite assertion applies");
    assert_eq!(d["flagged"], true, "its picked-frame assertion applies");
    assert_eq!(tag_paths(&d), vec!["Albums/Trip"]);

    // --- sync deltas from the linker ---
    let v = b
        .sync(
            &app,
            json!({"cursor": "b:1", "assets": [
                {"local_id": "B70", "hidden": true, "edited": false, "burst_id": "X",
                 "taken_at": "2001-02-03T04:05:06Z", "location": {"lat": 10.0, "lon": 20.0},
                 "favorite": false, "albums": []}
            ]}),
        )
        .await;
    let r0 = &v["results"][0];
    assert_eq!(r0["outcome"], "rejected", "{v}");
    assert_eq!(r0["reason"], "not_owner");
    assert!(r0.get("media_id").is_none(), "{v}");
    assert_eq!(
        v["cursor"], "b:1",
        "a not_owner refusal is final and does not hold the cursor back"
    );
    let d = detail(&mut admin, m).await;
    assert_eq!(d["rating"], 0, "the link's own favourite was undone");
    assert_eq!(
        tag_paths(&d),
        Vec::<String>::new(),
        "its album claim released"
    );
    let mut expect = before.clone();
    expect["flagged"] = json!(true); // still held by B's picked-frame assertion
    assert_eq!(item_fields(&d), expect, "nothing else changed");

    // Link-owned fields alone are applied normally, without a media id.
    let v = b
        .sync(
            &app,
            json!({"assets": [{"local_id": "B70", "favorite": true, "burst_picked": false}]}),
        )
        .await;
    assert_eq!(outcomes(&v), vec!["applied"]);
    assert!(v["results"][0].get("media_id").is_none(), "{v}");
    let d = detail(&mut admin, m).await;
    assert_eq!(
        (d["rating"].clone(), d["flagged"].clone()),
        (json!(5), json!(false))
    );

    // Deletions of known content: ignored, no id.
    let v = b
        .sync(
            &app,
            json!({"assets": [{"local_id": "B70", "deleted": true}]}),
        )
        .await;
    assert_eq!(outcomes(&v), vec!["ignored"]);
    assert!(v["results"][0].get("media_id").is_none(), "{v}");
    assert_eq!(detail(&mut admin, m).await["trashed_at"], Value::Null);

    // The creator keeps full authority.
    let v = a
        .sync(
            &app,
            json!({"assets": [{"local_id": "A70", "hidden": true, "taken_at": "2001-02-03T04:05:06Z"}]}),
        )
        .await;
    assert_eq!(outcomes(&v), vec!["applied"]);
    assert_eq!(v["results"][0]["media_id"], m);
    assert_eq!(detail(&mut admin, m).await["hidden"], true);

    // --- further resources never attach to an item the device did not create: an
    // `edited` rendition (or an `attach_to`) becomes the device's own item ---
    let current = current_role(&detail(&mut admin, m).await);
    let (state, e) = b
        .upload(
            &app,
            &photo(71),
            "IMG_70_edit.JPG",
            json!({"local_id": "B70", "resource_role": "edited"}),
        )
        .await;
    assert_eq!(state, "imported");
    assert_ne!(e, m);
    let (_, e2) = b
        .upload(
            &app,
            &photo(72),
            "attach.JPG",
            json!({"local_id": "B72", "resource_role": "edited", "attach_to": m}),
        )
        .await;
    assert_ne!(e2, m);
    let d = detail(&mut admin, m).await;
    assert_eq!(
        current_role(&d),
        current,
        "the item's rendition is untouched"
    );
    assert_eq!(
        d["files"].as_array().map(Vec::len),
        before["files"].as_u64().map(|n| n as usize)
    );

    // --- finish answered `duplicate`: no media id for the linker either ---
    let dup = photo(73);
    let req = json!({"sha256": sha(&dup), "size": dup.len(), "file_name": "d.jpg",
                     "client_meta": {"local_id": "B73"}});
    let r = b.call(&app, "POST", "/api/v1/uploads", Some(&req)).await;
    assert_eq!(r.status, 201, "{}", body(&r));
    let id = r.json::<Value>()["id"].as_i64().unwrap();
    let token = r.header("upload-token").unwrap().to_owned();
    let (_, m73) = a
        .upload(&app, &dup, "IMG_73.JPG", json!({"local_id": "A73"}))
        .await;
    let r = app
        .send(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/v1/uploads/{id}"))
                .header("upload-token", &token)
                .header("upload-offset", "0")
                .header("content-type", "application/offset+octet-stream")
                .body(Body::from(dup.clone()))
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, 204, "{}", body(&r));
    let finish = || {
        Request::builder()
            .method("POST")
            .uri(format!("/api/v1/uploads/{id}/finish"))
            .header("upload-token", &token)
            .body(Body::empty())
            .unwrap()
    };
    let r = app.send(finish()).await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let v: Value = r.json();
    assert_eq!(v["state"], "duplicate");
    assert_ne!(v["media_id"], m73);
    let again: Value = app.send(finish()).await.json();
    assert_eq!(again, v, "a repeated finish answers the same");
}

/// Album events (album_mapping = event) never move an item the device did not create.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn album_events_only_move_own_items() {
    let app = app_with(|c| c.sync.album_mapping = gallery_types::api::sync::AlbumMapping::Event);
    let (mut admin, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let mut a = pair(&app, &mut admin, None).await;
    let mut b = pair(&app, &mut admin, None).await;
    let orig = photo(80);
    let (_, m) = a
        .upload(&app, &orig, "IMG_80.JPG", json!({"local_id": "A80"}))
        .await;
    let event = detail(&mut admin, m).await["event_id"].clone();
    b.upload(
        &app,
        &orig,
        "dup.jpg",
        json!({"local_id": "B80", "albums": ["Holiday"]}),
    )
    .await;
    assert_eq!(detail(&mut admin, m).await["event_id"], event);
    let v = b
        .sync(
            &app,
            json!({"assets": [{"local_id": "B80", "albums": ["Other"]}]}),
        )
        .await;
    assert_eq!(outcomes(&v), vec!["applied"]);
    assert_eq!(detail(&mut admin, m).await["event_id"], event);
    // The creator's album does move it.
    a.sync(
        &app,
        json!({"assets": [{"local_id": "A80", "albums": ["Mine"]}]}),
    )
    .await;
    assert_ne!(detail(&mut admin, m).await["event_id"], event);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deletions_are_ignored_when_propagation_is_disabled() {
    let app = app_with(|_| {});
    let (mut admin, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let mut a = pair(&app, &mut admin, None).await;
    let (_, m) = a
        .upload(&app, &photo(50), "IMG_9.JPG", json!({"local_id": "9"}))
        .await;
    let r = a.call(&app, "GET", "/api/v1/sync/state", None).await;
    assert_eq!(r.json::<Value>()["rules"]["propagate_deletions"], false);
    let v = a
        .sync(
            &app,
            json!({"cursor": "g1", "assets": [{"local_id": "9", "deleted": true}]}),
        )
        .await;
    assert_eq!(outcomes(&v), vec!["ignored"]);
    assert_eq!(v["cursor"], "g1");
    assert_eq!(detail(&mut admin, m).await["trashed_at"], Value::Null);
    // Browser sessions read the rules but send no deltas.
    let r = admin.get("/api/v1/sync/state").await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json::<Value>()["device_id"], Value::Null);
    let r = admin
        .post("/api/v1/sync/assets", &json!({"assets": []}))
        .await;
    assert_eq!(r.error_code(), ErrorCode::ValidationFailed);

    // An upload token of a revoked device stops working even if it was issued after
    // the revocation cleanup ran (simulated: revoked without cleanup).
    let data = photo(51);
    let req = json!({"sha256": sha(&data), "size": data.len(), "file_name": "x.jpg", "client_meta": {"local_id": "x"}});
    let r = a.call(&app, "POST", "/api/v1/uploads", Some(&req)).await;
    assert_eq!(r.status, 201, "{}", body(&r));
    let id = r.json::<Value>()["id"].as_i64().unwrap();
    let token = r.header("upload-token").unwrap().to_owned();
    let head = |token: String| {
        Request::builder()
            .method("HEAD")
            .uri(format!("/api/v1/uploads/{id}"))
            .header("upload-token", token)
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(app.send(head(token.clone())).await.status, 200);
    let dev = a.id;
    app.state()
        .db()
        .write(move |tx| {
            tx.execute("UPDATE devices SET revoked_at = 1 WHERE id = ?1", [dev])
                .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(app.send(head(token)).await.status, 401);
}

// ----- credential lifecycle (docs/SECURITY.md "Credential lifecycle") ---------------

/// An editor invited by the admin and enrolled with password + TOTP; returns its
/// logged-in browser, TOTP secret and user id.
async fn invite_editor<'a>(
    app: &'a TestApp,
    admin: &mut Browser<'_>,
    username: &str,
) -> (Browser<'a>, Vec<u8>, i64) {
    let r = admin
        .post(
            "/api/v1/admin/users",
            &json!({"username": username, "display_name": username, "role": "editor"}),
        )
        .await;
    assert_eq!(r.status, 201, "{}", body(&r));
    let v: Value = r.json();
    let id = v["user"]["user"]["id"].as_i64().unwrap();
    let token = v["invitation_token"].as_str().unwrap().to_owned();
    let mut b = Browser::new(app);
    let r = b
        .post(
            "/api/v1/auth/setup/begin",
            &json!({"setup_token": token, "username": username, "display_name": username, "method": "password"}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let begin: Value = r.json();
    let secret = common::data_encoding_base32(begin["totp"]["secret"].as_str().unwrap());
    let code = common::totp_now(app, &secret);
    let r = b
        .post(
            "/api/v1/auth/setup",
            &json!({"setup_token": token, "ceremony_id": begin["ceremony_id"],
                    "proof": {"method": "password", "password": PASSWORD, "totp_code": code}}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    (b, secret, id)
}

/// A browser upload; returns `(id, token)`.
async fn browser_upload(b: &mut Browser<'_>, data: &[u8]) -> (i64, String) {
    let r = b
        .post(
            "/api/v1/uploads",
            &json!({"sha256": sha(data), "size": data.len(), "file_name": "w.jpg", "client_meta": {}}),
        )
        .await;
    assert_eq!(r.status, 201, "{}", body(&r));
    (
        r.json::<Value>()["id"].as_i64().unwrap(),
        r.header("upload-token").unwrap().to_owned(),
    )
}

/// A device upload that is created but not transferred; returns `(id, token)`.
async fn device_upload(app: &TestApp, p: &mut Phone, data: &[u8], local: &str) -> (i64, String) {
    let req = json!({"sha256": sha(data), "size": data.len(), "file_name": "p.jpg",
                     "client_meta": {"local_id": local}});
    let r = p.call(app, "POST", "/api/v1/uploads", Some(&req)).await;
    assert_eq!(r.status, 201, "{}", body(&r));
    (
        r.json::<Value>()["id"].as_i64().unwrap(),
        r.header("upload-token").unwrap().to_owned(),
    )
}

async fn head_status(app: &TestApp, (id, token): &(i64, String)) -> u16 {
    app.send(
        Request::builder()
            .method("HEAD")
            .uri(format!("/api/v1/uploads/{id}"))
            .header("upload-token", token)
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .status
    .as_u16()
}

async fn admin_patch_user(admin: &mut Browser<'_>, id: i64, patch: Value) {
    let r = admin
        .send("PATCH", &format!("/api/v1/admin/users/{id}"), Some(&patch))
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upload_tokens_die_with_their_authority() {
    let app = app_with(|_| {});
    let (mut admin, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let (mut ivan, ivan_secret, ivan_id) = invite_editor(&app, &mut admin, "ivan").await;
    let mut phone = pair(&app, &mut ivan, None).await;

    // Logout kills the browser's upload tokens, not the phone's.
    let web = browser_upload(&mut ivan, &photo(90)).await;
    let dev = device_upload(&app, &mut phone, &photo(91), "P91").await;
    assert_eq!(head_status(&app, &web).await, 200);
    let r = ivan.post("/api/v1/auth/logout", &json!({})).await;
    assert_eq!(r.status, 204, "{}", body(&r));
    assert_eq!(
        head_status(&app, &web).await,
        401,
        "browser token died with logout"
    );
    assert_eq!(
        head_status(&app, &dev).await,
        200,
        "a phone is not logged out"
    );

    // Demotion below editor kills every upload token of the user.
    let mut ivan = Browser::new(&app);
    app.advance(std::time::Duration::from_secs(31));
    assert_eq!(
        common::login_password(&mut ivan, "ivan", PASSWORD, &ivan_secret)
            .await
            .status,
        200
    );
    let web = browser_upload(&mut ivan, &photo(92)).await;
    admin_patch_user(&mut admin, ivan_id, json!({"role": "viewer"})).await;
    assert_eq!(head_status(&app, &web).await, 401);
    assert_eq!(head_status(&app, &dev).await, 401);
    admin_patch_user(&mut admin, ivan_id, json!({"role": "editor"})).await;

    // So does disabling the user.
    phone.dev.token = None;
    let r = phone
        .call(&app, "POST", "/api/v1/devices/token", Some(&json!({})))
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    phone.dev.token = Some(
        r.json::<Value>()["access_token"]
            .as_str()
            .unwrap()
            .to_owned(),
    );
    let dev = device_upload(&app, &mut phone, &photo(93), "P93").await;
    assert_eq!(head_status(&app, &dev).await, 200);
    admin_patch_user(&mut admin, ivan_id, json!({"disabled": true})).await;
    assert_eq!(head_status(&app, &dev).await, 401);
    admin_patch_user(&mut admin, ivan_id, json!({"disabled": false})).await;

    // `gallery user reset` revokes the devices with the same cleanup as unpairing:
    // upload tokens, reference faces and their files.
    let mut ivan = Browser::new(&app);
    app.advance(std::time::Duration::from_secs(31));
    assert_eq!(
        common::login_password(&mut ivan, "ivan", PASSWORD, &ivan_secret)
            .await
            .status,
        200
    );
    let mut phone = pair(&app, &mut ivan, Some(&["upload", "sync", "people"])).await;
    let dev = device_upload(&app, &mut phone, &photo(94), "P94").await;
    let r = admin.post("/api/v1/people", &json!({"name": "Пётр"})).await;
    let person = r.json::<Value>()["id"].as_i64().unwrap();
    let path = format!("/api/v1/people/{person}/reference-faces?source=contact&external_id=C-9");
    let r = phone
        .call_bytes(&app, &path, "image/jpeg", &photo(95))
        .await;
    assert_eq!(r.status, 201, "{}", body(&r));
    let companions = gallery_server::ingest_setup::companions_dir(app.state().config());
    let files = |dir: &std::path::Path| -> usize { walk(dir.join("reference-faces").as_path()) };
    assert_eq!(files(&companions), 1);
    let (config, now) = (app.state().config().clone(), app.now());
    tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        gallery_server::user_cli::run(
            &config,
            gallery_server::cli::UserCommand::Reset {
                username: "ivan".into(),
            },
            now,
            &mut out,
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(head_status(&app, &dev).await, 401);
    assert_eq!(files(&companions), 0, "reference image removed");
    let left: i64 = app
        .state()
        .db()
        .read(|tx| {
            tx.query_row("SELECT count(*) FROM reference_faces", [], |r| r.get(0))
                .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(left, 0);
}

fn walk(dir: &std::path::Path) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    rd.flatten()
        .map(|e| {
            if e.path().is_dir() {
                walk(&e.path())
            } else {
                1
            }
        })
        .sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pairing_scopes_are_limited_by_the_creators_role() {
    let app = app_with(|_| {});
    let (mut admin, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let (mut ivan, _s, ivan_id) = invite_editor(&app, &mut admin, "ivan").await;
    let pairing = |scopes: Value| json!({ "scopes": scopes });
    let r = ivan
        .post(
            "/api/v1/account/devices/pairing",
            &pairing(json!(["upload", "library"])),
        )
        .await;
    assert_eq!(r.error_code(), ErrorCode::Forbidden, "{}", body(&r));
    let r = ivan
        .post(
            "/api/v1/account/devices/pairing",
            &pairing(json!(["upload", "sync", "people"])),
        )
        .await;
    assert_eq!(r.status, 201, "{}", body(&r));
    let r = admin
        .post(
            "/api/v1/account/devices/pairing",
            &pairing(json!(["library"])),
        )
        .await;
    assert_eq!(r.status, 201, "{}", body(&r));
    // A viewer may grant only `people`.
    admin_patch_user(&mut admin, ivan_id, json!({"role": "viewer"})).await;
    let mut ivan = Browser::new(&app);
    app.advance(std::time::Duration::from_secs(31));
    assert_eq!(
        common::login_password(&mut ivan, "ivan", PASSWORD, &_s)
            .await
            .status,
        200
    );
    let r = ivan
        .post("/api/v1/account/devices/pairing", &json!({}))
        .await;
    assert_eq!(
        r.error_code(),
        ErrorCode::Forbidden,
        "default scopes need editor"
    );
    let r = ivan
        .post(
            "/api/v1/account/devices/pairing",
            &pairing(json!(["people"])),
        )
        .await;
    assert_eq!(r.status, 201, "{}", body(&r));
}

/// A request authenticated just before its device was unpaired writes nothing after
/// the revocation: the check runs inside each writing transaction.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoked_device_writes_nothing() {
    let app = app_with(|_| {});
    let (mut admin, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let mut a = pair(&app, &mut admin, Some(&["upload", "sync", "people"])).await;
    let orig = photo(96);
    let (_, m) = a
        .upload(&app, &orig, "IMG_96.JPG", json!({"local_id": "A96"}))
        .await;
    let r = admin.post("/api/v1/people", &json!({"name": "Оля"})).await;
    let person = gallery_types::PersonId(r.json::<Value>()["id"].as_i64().unwrap());
    // Revoked without the cleanup, as if the request had passed authentication first.
    let dev = a.id;
    app.state()
        .db()
        .write(move |tx| {
            tx.execute("UPDATE devices SET revoked_at = 1 WHERE id = ?1", [dev])
                .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    let device = gallery_types::DeviceId(dev);
    let state = app.state();
    let req: gallery_types::api::sync::SyncAssetsRequest = serde_json::from_value(
        json!({"cursor": "late", "assets": [{"local_id": "A96", "hidden": true}]}),
    )
    .unwrap();
    let err = state
        .sync()
        .apply(device, req, gallery_types::Visibility::All, app.now())
        .await
        .unwrap_err();
    let api = gallery_server::error::ApiError::from(err);
    assert_eq!(api.code(), ErrorCode::DeviceRevoked);
    assert_eq!(detail(&mut admin, m).await["hidden"], false);
    let err = gallery_server::phone_people::store_reference_face(
        state,
        device,
        person,
        gallery_types::api::people::PersonLinkSource::Contact,
        "C-1",
        &photo(97),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::DeviceRevoked);
    // Rows keyed by the device cannot be created by any code path.
    let r = state
        .db()
        .write(move |tx| {
            tx.execute(
                "INSERT INTO asset_links (device_id, local_id, variant, media_id, created_at, updated_at) \
                 VALUES (?1, 'late', 'original', ?2, 1, 1)",
                gallery_db::rusqlite::params![dev, m],
            )
            .map_err(gallery_db::Error::from)
        })
        .await;
    let api = gallery_server::error::ApiError::from(r.unwrap_err());
    assert_eq!(api.code(), ErrorCode::DeviceRevoked);
}

/// Logout clears the cookie and the site data even when the session already expired,
/// and still revokes (and audits) that session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn logout_clears_site_data_after_expiry() {
    let app = app_with(|_| {});
    let (mut admin, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let stale = admin.cookie.clone();
    app.advance(std::time::Duration::from_secs(8 * 24 * 3600));
    assert_eq!(admin.get("/api/v1/account").await.status, 401, "expired");
    let r = admin.post("/api/v1/auth/logout", &json!({})).await;
    assert_eq!(r.status, 204, "{}", body(&r));
    assert_eq!(r.header("clear-site-data"), Some("\"cache\", \"storage\""));
    assert!(r.header("set-cookie").is_some());
    let revoked: i64 = app
        .state()
        .db()
        .read(move |tx| {
            let hash = common::sha256(stale.unwrap().as_bytes());
            tx.query_row(
                "SELECT count(*) FROM sessions WHERE token_hash = ?1 AND revoked_at IS NOT NULL",
                [&hash[..]],
                |r| r.get(0),
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(revoked, 1);
    // Without any cookie it is still a clean 204.
    let r = Browser::new(&app)
        .post("/api/v1/auth/logout", &json!({}))
        .await;
    assert_eq!(r.status, 204);
    assert!(r.header("clear-site-data").is_some());
}

/// Reference images no row points to (person deleted: the rows cascade) are swept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orphaned_reference_images_are_swept() {
    let app = app_with(|_| {});
    let (mut admin, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let mut a = pair(&app, &mut admin, Some(&["upload", "sync", "people"])).await;
    let r = admin.post("/api/v1/people", &json!({"name": "Ира"})).await;
    let person = r.json::<Value>()["id"].as_i64().unwrap();
    let path = format!("/api/v1/people/{person}/reference-faces?source=contact&external_id=C-2");
    let r = a.call_bytes(&app, &path, "image/jpeg", &photo(98)).await;
    assert_eq!(r.status, 201, "{}", body(&r));
    let companions = gallery_server::ingest_setup::companions_dir(app.state().config());
    assert_eq!(walk(&companions.join("reference-faces")), 1);
    let r = admin
        .send("DELETE", &format!("/api/v1/people/{person}"), None)
        .await;
    assert!(r.status.is_success(), "{}", body(&r));
    let db = app.state().db().clone();
    // Too young: kept (another process may not have committed its row yet).
    assert_eq!(
        gallery_server::phone_people::sweep_reference_files(&db, companions.clone())
            .await
            .unwrap(),
        0
    );
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for e in walkdir(&companions.join("reference-faces")) {
        std::fs::File::options()
            .write(true)
            .open(&e)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    assert_eq!(
        gallery_server::phone_people::sweep_reference_files(&db, companions.clone())
            .await
            .unwrap(),
        1
    );
    assert_eq!(walk(&companions.join("reference-faces")), 0);
}

fn walkdir(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.flatten()
        .flat_map(|e| {
            if e.path().is_dir() {
                walkdir(&e.path())
            } else {
                vec![e.path()]
            }
        })
        .collect()
}

/// `PATCH` of a whole upload and `finish` with its token; returns the finish answer.
async fn transfer_and_finish(app: &TestApp, (id, token): &(i64, String), data: &[u8]) -> Value {
    let r = app
        .send(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/v1/uploads/{id}"))
                .header("upload-token", token)
                .header("upload-offset", "0")
                .header("content-type", "application/offset+octet-stream")
                .body(Body::from(data.to_vec()))
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, 204, "{}", body(&r));
    let r = app
        .send(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/uploads/{id}/finish"))
                .header("upload-token", token)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    r.json()
}

/// Hidden items exist only for administrators (docs/SECURITY.md "Hidden media"). An
/// editor's phone may still upload its hidden assets (they arrive hidden) and hide its
/// own items, but not unhide them; no answer to the editor's browser carries the id of
/// hidden content.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hidden_items_for_an_editors_phone_and_browser() {
    let app = app_with(|c| c.sync.upload_hidden = true);
    let (mut admin, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let (mut ed, _ed_secret, _ed_id) = invite_editor(&app, &mut admin, "erik").await;
    let mut phone = pair(&app, &mut ed, None).await;

    // `client_meta.hidden` at upload applies: the item arrives hidden, and its creator
    // is told its id.
    let p1 = photo(81);
    let (state, m1) = phone
        .upload(
            &app,
            &p1,
            "IMG_81.JPG",
            json!({"local_id": "E81", "hidden": true}),
        )
        .await;
    assert_eq!(state, "imported");
    assert!(m1 > 0);
    assert_eq!(detail(&mut admin, m1).await["hidden"], true);
    let probe = json!({"items": [{"sha256": sha(&p1), "size": p1.len()}]});
    let r = phone
        .call(&app, "POST", "/api/v1/uploads/check", Some(&probe))
        .await;
    assert_eq!(r.json::<Value>()["items"][0]["media_id"], m1);

    // `hidden: false` from a non-admin's phone does not unhide its own item.
    let v = phone
        .sync(
            &app,
            json!({"assets": [{"local_id": "E81", "hidden": false}]}),
        )
        .await;
    assert_eq!(outcomes(&v), ["unchanged"], "{v}");
    assert_eq!(detail(&mut admin, m1).await["hidden"], true);

    // `hidden: true` hides its own item.
    let p2 = photo(82);
    let (_, m2) = phone
        .upload(&app, &p2, "IMG_82.JPG", json!({"local_id": "E82"}))
        .await;
    assert_eq!(detail(&mut admin, m2).await["hidden"], false);
    let v = phone
        .sync(
            &app,
            json!({"assets": [{"local_id": "E82", "hidden": true}]}),
        )
        .await;
    assert_eq!(outcomes(&v), ["applied"], "{v}");
    assert_eq!(detail(&mut admin, m2).await["hidden"], true);
    // To the editor's browser the hidden items do not exist.
    let r = ed.get(&format!("/api/v1/media/{m2}")).await;
    assert_eq!(r.status, 404, "{}", body(&r));

    // An administrator's phone may unhide its own item.
    let mut admin_phone = pair(&app, &mut admin, None).await;
    let p4 = photo(84);
    let (_, m4) = admin_phone
        .upload(
            &app,
            &p4,
            "IMG_84.JPG",
            json!({"local_id": "A84", "hidden": true}),
        )
        .await;
    assert_eq!(detail(&mut admin, m4).await["hidden"], true);
    let v = admin_phone
        .sync(
            &app,
            json!({"assets": [{"local_id": "A84", "hidden": false}]}),
        )
        .await;
    assert_eq!(outcomes(&v), ["applied"], "{v}");
    assert_eq!(detail(&mut admin, m4).await["hidden"], false);

    // The editor's browser: check, known and finish never carry a hidden item's id.
    let r = ed.post("/api/v1/uploads/check", &probe).await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let item = r.json::<Value>()["items"][0].clone();
    assert_eq!(item["status"], "known", "{item}");
    assert!(item.get("media_id").is_none(), "{item}");
    let r = admin.post("/api/v1/uploads/check", &probe).await;
    assert_eq!(r.json::<Value>()["items"][0]["media_id"], m1);
    let req =
        json!({"sha256": sha(&p1), "size": p1.len(), "file_name": "x.jpg", "client_meta": {}});
    let r = ed.post("/api/v1/uploads", &req).await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let v: Value = r.json();
    assert_eq!(v["state"], "known", "{v}");
    let handle = v["media_id"].as_i64().unwrap();
    assert!(handle < 0, "{v}");
    let r = ed.post("/api/v1/uploads", &req).await;
    assert_eq!(
        r.json::<Value>()["media_id"],
        handle,
        "the handle is stable"
    );
    let r = admin.post("/api/v1/uploads", &req).await;
    assert_eq!(r.json::<Value>()["media_id"], m1);
    // A browser upload that turns out to duplicate content the phone made hidden
    // meanwhile.
    let p3 = photo(83);
    let started = browser_upload(&mut ed, &p3).await;
    let (state, m3) = phone
        .upload(
            &app,
            &p3,
            "IMG_83.JPG",
            json!({"local_id": "E83", "hidden": true}),
        )
        .await;
    assert_eq!(state, "imported");
    let v = transfer_and_finish(&app, &started, &p3).await;
    assert_eq!(v["state"], "duplicate", "{v}");
    let id = v["media_id"].as_i64().unwrap();
    assert!(id < 0 && id != m3, "{v}");
}
