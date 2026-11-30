//! Device pairing and DPoP-bound access tokens over the in-process server with real
//! authentication (`docs/PROTOCOL.md` §1–5): a test client pairs, obtains tokens and
//! calls the API; negative cases cover the nonce flow, replayed proofs, wrong `htu`,
//! wrong keys, missing `ath`, scopes and revocation.

mod common;

use std::time::Duration;

use serde_json::{Value, json};

use common::{Browser, Device, setup_password_admin};
use gallery_server::testing::{TEST_ORIGIN, TestApp, TestResponse};
use gallery_types::api::ErrorCode;

const PASSWORD: &str = "correct horse battery staple";

fn real_app() -> TestApp {
    TestApp::with_config(|c| c.dev.insecure_stub_auth = false)
}

fn body(r: &TestResponse) -> String {
    String::from_utf8_lossy(&r.body).into_owned()
}

fn assert_dpop_error(r: &TestResponse, code: ErrorCode, name: &str) {
    assert_eq!(r.status, 401, "{}", body(r));
    assert_eq!(r.error_code(), code, "{}", body(r));
    assert_eq!(
        r.header("www-authenticate"),
        Some(format!("DPoP error=\"{name}\", algs=\"ES256\"").as_str())
    );
}

async fn pairing_code(admin: &mut Browser<'_>, scopes: Option<&[&str]>) -> String {
    let req = match scopes {
        Some(s) => json!({ "scopes": s }),
        None => json!({}),
    };
    let r = admin.post("/api/v1/account/devices/pairing", &req).await;
    assert_eq!(r.status, 201, "{}", body(&r));
    let v: Value = r.json();
    let code = v["code"].as_str().unwrap().to_owned();
    assert_eq!(code.len(), 26);
    assert!(
        code.bytes()
            .all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b))
    );
    assert_eq!(v["server_url"], TEST_ORIGIN);
    assert_eq!(
        v["qr_payload"],
        format!("gallery-pair:v1?server=https%3A%2F%2Fgallery.test&code={code}")
    );
    assert!(v["qr_svg"].as_str().unwrap().contains("<svg"));
    code
}

/// Pairs `device` with `code`, retrying once after `use_dpop_nonce` as clients do (a
/// device without a nonce always gets that answer first).
async fn pair(app: &TestApp, device: &mut Device, code: &str) -> TestResponse {
    let req = json!({"code": code, "name": "Anna's phone", "platform": "android", "public_key_jwk": device.jwk()});
    let fresh = device.nonce.is_none();
    let r = device
        .send(app, "POST", "/api/v1/devices/pair", Some(&req))
        .await;
    if fresh {
        assert_dpop_error(&r, ErrorCode::UseDpopNonce, "use_dpop_nonce");
        assert!(device.nonce.is_some(), "a nonce comes with the error");
    } else if r.status != 401 || r.error_code() != ErrorCode::UseDpopNonce {
        return r;
    }
    device
        .send(app, "POST", "/api/v1/devices/pair", Some(&req))
        .await
}

async fn refresh(app: &TestApp, device: &mut Device) -> TestResponse {
    let token = device.token.take();
    let r = device
        .send(app, "POST", "/api/v1/devices/token", Some(&json!({})))
        .await;
    if r.status == 200 {
        device.token = Some(
            r.json::<Value>()["access_token"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    } else {
        device.token = token;
    }
    r
}

#[tokio::test]
async fn pairing_token_and_api_calls() {
    let app = real_app();
    let (mut admin, secret) = setup_password_admin(&app, "anna", PASSWORD).await;

    // --- pairing (default scopes) ---
    let code = pairing_code(&mut admin, None).await;
    let mut phone = Device::new();
    let r = pair(&app, &mut phone, &code).await;
    assert_eq!(r.status, 201, "{}", body(&r));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert!(r.header("dpop-nonce").is_some());
    let paired: Value = r.json();
    assert_eq!(paired["user"]["username"], "anna");
    assert_eq!(paired["token"]["token_type"], "DPoP");
    assert_eq!(paired["token"]["scopes"], json!(["upload", "sync"]));
    let device_id = paired["device_id"].as_i64().unwrap();
    phone.token = Some(paired["token"]["access_token"].as_str().unwrap().to_owned());

    // The code is single use, even for another key.
    let mut thief = Device::new();
    let r = pair(&app, &mut thief, &code).await;
    assert_eq!(r.error_code(), ErrorCode::PairingCodeInvalid);

    // --- API call with the token ---
    let r = phone.send(&app, "GET", "/api/v1/sync/state", None).await;
    assert_eq!(r.status, 200, "passed authorisation: {}", body(&r));
    assert_eq!(r.json::<Value>()["device_id"], device_id);
    // No `library` scope: the library is out of reach.
    let r = phone
        .send(&app, "GET", "/api/v1/changes?since=0", None)
        .await;
    assert_eq!(r.error_code(), ErrorCode::ScopeMissing, "{}", body(&r));
    // A device credential never falls back to the cookie and is CSRF-exempt.
    let r = phone.send(&app, "GET", "/api/v1/account", None).await;
    assert_eq!(r.error_code(), ErrorCode::Forbidden, "{}", body(&r));

    // --- token refresh ---
    let old = phone.token.clone().unwrap();
    let r = refresh(&app, &mut phone).await;
    assert_eq!(r.status, 200, "{}", body(&r));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert_ne!(phone.token.as_deref(), Some(old.as_str()));
    assert_eq!(r.json::<Value>()["expires_in"], 600);

    // Tokens expire.
    app.advance(Duration::from_secs(601));
    let r = phone.send(&app, "GET", "/api/v1/sync/state", None).await;
    if r.error_code() == ErrorCode::UseDpopNonce {
        // The nonce may have rolled over as well; retry once as clients do.
        let r = phone.send(&app, "GET", "/api/v1/sync/state", None).await;
        assert_dpop_error(&r, ErrorCode::InvalidToken, "invalid_token");
    } else {
        assert_dpop_error(&r, ErrorCode::InvalidToken, "invalid_token");
    }
    assert_eq!(refresh(&app, &mut phone).await.status, 200);

    // --- a library-scoped device reads the library ---
    let r = common::login_password(&mut admin, "anna", PASSWORD, &secret).await;
    assert_eq!(r.status, 200, "re-authentication: {}", body(&r));
    let code = pairing_code(&mut admin, Some(&["upload", "sync", "library"])).await;
    let mut tablet = Device::new();
    let r = pair(&app, &mut tablet, &code).await;
    assert_eq!(r.status, 201, "{}", body(&r));
    tablet.token = Some(
        r.json::<Value>()["token"]["access_token"]
            .as_str()
            .unwrap()
            .to_owned(),
    );
    let r = tablet
        .send(&app, "GET", "/api/v1/changes?since=0", None)
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));

    // --- the same key cannot be registered twice ---
    let code = pairing_code(&mut admin, None).await;
    let r = pair(&app, &mut tablet, &code).await;
    assert_eq!(r.error_code(), ErrorCode::AlreadyExists, "{}", body(&r));

    // --- revocation ---
    let devices: Value = admin.get("/api/v1/account/devices").await.json();
    assert_eq!(devices["items"].as_array().unwrap().len(), 2);
    let r = admin
        .send(
            "DELETE",
            &format!("/api/v1/account/devices/{device_id}"),
            None,
        )
        .await;
    assert_eq!(r.status, 204);
    let r = phone.send(&app, "GET", "/api/v1/sync/state", None).await;
    assert_dpop_error(&r, ErrorCode::InvalidToken, "invalid_token");
    let r = refresh(&app, &mut phone).await;
    assert_eq!(r.error_code(), ErrorCode::DeviceRevoked, "{}", body(&r));
    assert_eq!(
        tablet
            .send(&app, "GET", "/api/v1/changes?since=0", None)
            .await
            .status,
        200
    );

    // Audit trail.
    let audit: Value = admin.get("/api/v1/admin/audit?limit=200").await.json();
    let actions: Vec<&str> = audit["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["action"].as_str().unwrap())
        .collect();
    for a in [
        "pairing_created",
        "device_paired",
        "pairing_failed",
        "device_revoked",
    ] {
        assert!(actions.contains(&a), "{a} missing from {actions:?}");
    }
}

#[tokio::test]
async fn dpop_negative_cases() {
    let app = real_app();
    let (mut admin, secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let code = pairing_code(&mut admin, Some(&["upload", "sync", "library"])).await;
    let mut phone = Device::new();
    let r = pair(&app, &mut phone, &code).await;
    assert_eq!(r.status, 201, "{}", body(&r));
    phone.token = Some(
        r.json::<Value>()["token"]["access_token"]
            .as_str()
            .unwrap()
            .to_owned(),
    );
    let path = "/api/v1/changes?since=0";
    let htu_path = "/api/v1/changes";

    // Replayed proof (same jti).
    let proof = phone.proof(&app, "GET", htu_path);
    let r = phone
        .send_with(&app, "GET", path, proof.clone(), None)
        .await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let r = phone.send_with(&app, "GET", path, proof, None).await;
    assert_dpop_error(&r, ErrorCode::InvalidDpopProof, "invalid_dpop_proof");

    // Wrong htu (another path, another origin) and wrong htm.
    for (method, htu) in [
        ("GET", format!("{TEST_ORIGIN}/api/v1/media")),
        ("GET", "https://evil.example/api/v1/changes".to_owned()),
        ("POST", format!("{TEST_ORIGIN}{htu_path}")),
    ] {
        let mut c = phone.claims(&app, "GET", htu_path);
        c["htu"] = htu.into();
        c["htm"] = method.into();
        let proof = phone.sign(&phone.jwk(), &c);
        let r = phone.send_with(&app, "GET", path, proof, None).await;
        assert_dpop_error(&r, ErrorCode::InvalidDpopProof, "invalid_dpop_proof");
    }

    // Stale iat.
    let mut c = phone.claims(&app, "GET", htu_path);
    c["iat"] = (app.now().as_unix_secs() - 120).into();
    let r = phone
        .send_with(&app, "GET", path, phone.sign(&phone.jwk(), &c), None)
        .await;
    assert_dpop_error(&r, ErrorCode::InvalidDpopProof, "invalid_dpop_proof");

    // Missing and wrong ath.
    let mut c = phone.claims(&app, "GET", htu_path);
    c.as_object_mut().unwrap().remove("ath");
    let r = phone
        .send_with(&app, "GET", path, phone.sign(&phone.jwk(), &c), None)
        .await;
    assert_dpop_error(&r, ErrorCode::InvalidDpopProof, "invalid_dpop_proof");
    let mut c = phone.claims(&app, "GET", htu_path);
    c["ath"] = common::b64(&common::sha256(b"gat_other")).into();
    let r = phone
        .send_with(&app, "GET", path, phone.sign(&phone.jwk(), &c), None)
        .await;
    assert_dpop_error(&r, ErrorCode::InvalidDpopProof, "invalid_dpop_proof");

    // Wrong key: a valid proof by another key does not match the token's binding.
    let mut other = Device::new();
    other.nonce = phone.nonce.clone();
    other.token = phone.token.clone();
    let r = other.send(&app, "GET", path, None).await;
    assert_dpop_error(&r, ErrorCode::InvalidToken, "invalid_token");
    // A signature by another key over the phone's JWK does not verify.
    let forged = other.sign(&phone.jwk(), &phone.claims(&app, "GET", htu_path));
    let r = phone.send_with(&app, "GET", path, forged, None).await;
    assert_dpop_error(&r, ErrorCode::InvalidDpopProof, "invalid_dpop_proof");
    // DER signatures (what Android/iOS produce natively) are rejected.
    {
        use p256::ecdsa::Signature;
        use p256::ecdsa::signature::Signer;
        let header = json!({"typ": "dpop+jwt", "alg": "ES256", "jwk": phone.jwk()});
        let input = format!(
            "{}.{}",
            common::b64(header.to_string().as_bytes()),
            common::b64(phone.claims(&app, "GET", htu_path).to_string().as_bytes())
        );
        let sig: Signature = phone.key.sign(input.as_bytes());
        let der = format!("{input}.{}", common::b64(sig.to_der().as_bytes()));
        let r = phone.send_with(&app, "GET", path, der, None).await;
        assert_dpop_error(&r, ErrorCode::InvalidDpopProof, "invalid_dpop_proof");
    }

    // Stale nonce: after the nonce lifetime the server asks for a new one, and the
    // retry with it succeeds.
    app.advance(Duration::from_secs(11 * 60));
    assert_eq!(
        refresh(&app, &mut phone).await.error_code(),
        ErrorCode::UseDpopNonce
    );
    let r = refresh(&app, &mut phone).await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let r = phone.send(&app, "GET", path, None).await;
    assert_eq!(r.status, 200, "{}", body(&r));

    // An unknown nonce and a missing one.
    let mut c = phone.claims(&app, "GET", htu_path);
    c["nonce"] = "123.AAAAAAAAAAAAAAAAAAAAAA".into();
    let r = phone
        .send_with(&app, "GET", path, phone.sign(&phone.jwk(), &c), None)
        .await;
    assert_dpop_error(&r, ErrorCode::UseDpopNonce, "use_dpop_nonce");
    assert!(r.header("dpop-nonce").is_some());

    // A token without a proof, and a proof without a token.
    let r = app
        .send(
            axum::http::Request::get(path)
                .header(
                    "authorization",
                    format!("DPoP {}", phone.token.as_deref().unwrap()),
                )
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await;
    assert_dpop_error(&r, ErrorCode::InvalidDpopProof, "invalid_dpop_proof");
    let token = phone.token.take();
    let r = phone.send(&app, "GET", path, None).await;
    assert_eq!(r.error_code(), ErrorCode::Unauthenticated);
    phone.token = token;

    // An unknown device key cannot obtain a token.
    let mut stranger = Device::new();
    stranger.nonce = phone.nonce.clone();
    let r = refresh(&app, &mut stranger).await;
    assert_eq!(r.error_code(), ErrorCode::DeviceRevoked, "{}", body(&r));

    // Pairing: the body key must be the proof key; a nonce failure does not consume
    // the code.
    let r = common::login_password(&mut admin, "anna", PASSWORD, &secret).await;
    assert_eq!(r.status, 200, "re-authentication: {}", body(&r));
    let code = pairing_code(&mut admin, None).await;
    let mut tablet = Device::new();
    let req = json!({"code": code, "name": "Tablet", "platform": "ios", "public_key_jwk": Device::new().jwk()});
    tablet.nonce = phone.nonce.clone();
    let r = tablet
        .send(&app, "POST", "/api/v1/devices/pair", Some(&req))
        .await;
    assert_dpop_error(&r, ErrorCode::InvalidDpopProof, "invalid_dpop_proof");
    let mut fresh = Device::new();
    let r = pair(&app, &mut fresh, &code).await;
    assert_eq!(
        r.status,
        201,
        "the code survived the failed attempts: {}",
        body(&r)
    );
}

#[tokio::test]
async fn pairing_for_a_disabled_owner_is_audited_and_rate_limited() {
    let app = real_app();
    let (mut admin, _) = setup_password_admin(&app, "anna", PASSWORD).await;
    let code = pairing_code(&mut admin, None).await;
    let now = app.now().as_unix_ms();
    app.state()
        .db()
        .write(move |tx| {
            tx.execute("UPDATE users SET disabled_at = ?1", [now])
                .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    // Every attempt fails like an unknown code and counts against the client's IP,
    // until the limiter refuses further attempts.
    let mut phone = Device::new();
    let mut failures = 0;
    let limited = loop {
        let r = pair(&app, &mut phone, &code).await;
        if r.error_code() == ErrorCode::RateLimited {
            break true;
        }
        assert_eq!(
            r.error_code(),
            ErrorCode::PairingCodeInvalid,
            "{}",
            body(&r)
        );
        failures += 1;
        if failures > 30 {
            break false;
        }
    };
    assert!(limited, "no rate limit after {failures} failed pairings");
    let audited: i64 = app
        .state()
        .db()
        .read(|tx| {
            tx.query_row(
                "SELECT count(*) FROM audit_log \
                 WHERE action = 'pairing_failed' AND success = 0 AND user_id IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(audited, failures);
}

#[tokio::test]
async fn pairing_needs_recent_reauthentication_and_codes_expire() {
    let app = real_app();
    let (mut admin, secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let code = pairing_code(&mut admin, None).await;

    // Codes live 5 minutes.
    app.advance(Duration::from_secs(5 * 60 + 1));
    let mut phone = Device::new();
    let r = pair(&app, &mut phone, &code).await;
    assert_eq!(r.error_code(), ErrorCode::PairingCodeInvalid);

    // After the re-authentication window, creating a code needs a fresh login.
    app.advance(Duration::from_secs(6 * 60));
    let r = admin
        .post("/api/v1/account/devices/pairing", &json!({}))
        .await;
    assert_eq!(r.error_code(), ErrorCode::ReauthRequired);
    let r = common::login_password(&mut admin, "anna", PASSWORD, &secret).await;
    assert_eq!(r.status, 200, "{}", body(&r));
    let code = pairing_code(&mut admin, None).await;
    let r = pair(&app, &mut phone, &code).await;
    assert_eq!(r.status, 201, "{}", body(&r));
}
