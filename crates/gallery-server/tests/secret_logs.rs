//! No secret reaches the log (DESIGN.md §10 "Secrets at rest"): every auth flow runs
//! with TRACE logging captured from all threads, then the log is searched for each
//! secret the flows handled — setup and invitation tokens, the password, the TOTP
//! secret, recovery codes, session cookies, pairing codes, access tokens, DPoP proofs
//! and the pepper / TOTP key material.

mod common;

use std::io::Write;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use common::{Browser, Device, SoftAuthenticator, b64, login_password, totp_now};
use gallery_server::testing::TestApp;

const PASSWORD: &str = "correct horse battery staple";
const PEPPER: &str = "pepper-material-do-not-log-0123456789";
const TOTP_KEY: &str = "totp-key-material-do-not-log-0123456789";

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;

    fn make_writer(&'a self) -> Capture {
        self.clone()
    }
}

#[tokio::test]
async fn auth_flows_log_no_secrets() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(capture.clone())
        .with_ansi(false)
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("only test in this binary");

    let keys = tempfile::tempdir().unwrap();
    let pepper_file = keys.path().join("pepper");
    let totp_file = keys.path().join("totp");
    std::fs::write(&pepper_file, format!("1:{PEPPER}\n")).unwrap();
    std::fs::write(&totp_file, TOTP_KEY).unwrap();
    let app = TestApp::with_config(|c| {
        c.dev.insecure_stub_auth = false;
        c.auth.pepper_file = Some(pepper_file.clone());
        c.auth.totp_key_file = Some(totp_file.clone());
    });
    let mut secrets: Vec<String> = vec![PASSWORD.into(), PEPPER.into(), TOTP_KEY.into()];

    // First-run setup with password + TOTP.
    let service = app.state().auth().service().clone();
    let setup_token = service.ensure_setup_token().await.unwrap().unwrap();
    secrets.push(setup_token.clone());
    let mut admin = Browser::new(&app);
    let v: Value = admin
        .post(
            "/api/v1/auth/setup/begin",
            &json!({"setup_token": setup_token, "username": "anna", "display_name": "Anna", "method": "password"}),
        )
        .await
        .json();
    let secret_b32 = v["totp"]["secret"].as_str().unwrap().to_owned();
    secrets.push(secret_b32.clone());
    let secret = common::data_encoding_base32(&secret_b32);
    let r = admin
        .post(
            "/api/v1/auth/setup",
            &json!({"setup_token": setup_token, "ceremony_id": v["ceremony_id"],
                    "proof": {"method": "password", "password": PASSWORD, "totp_code": totp_now(&app, &secret)}}),
        )
        .await;
    assert_eq!(r.status, 200);
    secrets.push(admin.cookie.clone().unwrap());

    // Failed and successful logins, recovery codes.
    let mut b = Browser::new(&app);
    secrets.push("wrong password here".into());
    b.post(
        "/api/v1/auth/password/login",
        &json!({"username": "anna", "password": "wrong password here"}),
    )
    .await;
    b.post(
        "/api/v1/auth/password/login",
        &json!({"username": "ghost", "password": PASSWORD}),
    )
    .await;
    let codes: Value = admin
        .post("/api/v1/account/recovery-codes", &json!({}))
        .await
        .json();
    let codes: Vec<String> = serde_json::from_value(codes["codes"].clone()).unwrap();
    secrets.extend(codes.iter().cloned());
    secrets.extend(codes.iter().map(|c| c.replace('-', "")));
    app.advance(std::time::Duration::from_secs(30));
    assert_eq!(
        login_password(&mut b, "anna", PASSWORD, &secret)
            .await
            .status,
        200
    );
    secrets.push(b.cookie.clone().unwrap());
    let v: Value = b
        .post(
            "/api/v1/auth/password/login",
            &json!({"username": "anna", "password": PASSWORD}),
        )
        .await
        .json();
    secrets.push(v["login_ticket"].as_str().unwrap().to_owned());
    let r = b
        .post(
            "/api/v1/auth/totp/verify",
            &json!({"login_ticket": v["login_ticket"], "code": codes[0], "method": "recovery_code"}),
        )
        .await;
    assert_eq!(r.status, 200);
    secrets.push(b.cookie.clone().unwrap());

    // Passkey registration and passwordless login.
    let begin: Value = admin
        .post("/api/v1/account/passkeys/begin", &json!({"name": "Laptop"}))
        .await
        .json();
    let mut soft = SoftAuthenticator::new();
    let cred = soft.register(&begin["options"]);
    let r = admin
        .post(
            "/api/v1/account/passkeys",
            &json!({"ceremony_id": begin["ceremony_id"], "credential": cred}),
        )
        .await;
    assert_eq!(r.status, 201);
    let begin: Value = Browser::new(&app)
        .post("/api/v1/auth/passkey/login/begin", &json!({}))
        .await
        .json();
    let assertion = soft.assert(&begin["options"], Some(0));
    let mut p = Browser::new(&app);
    let r = p
        .post(
            "/api/v1/auth/passkey/login/finish",
            &json!({"ceremony_id": begin["ceremony_id"], "credential": assertion}),
        )
        .await;
    assert_eq!(r.status, 200);
    secrets.push(p.cookie.clone().unwrap());

    // Invitation.
    let r = admin
        .post(
            "/api/v1/admin/users",
            &json!({"username": "ivan", "display_name": "Ivan", "role": "viewer"}),
        )
        .await;
    assert_eq!(r.status, 201);
    secrets.push(
        r.json::<Value>()["invitation_token"]
            .as_str()
            .unwrap()
            .to_owned(),
    );

    // Device pairing, token, API call, a failing call.
    let r = admin
        .post("/api/v1/account/devices/pairing", &json!({}))
        .await;
    assert_eq!(r.status, 201);
    let code = r.json::<Value>()["code"].as_str().unwrap().to_owned();
    secrets.push(code.clone());
    let mut phone = Device::new();
    let req =
        json!({"code": code, "name": "Phone", "platform": "ios", "public_key_jwk": phone.jwk()});
    phone
        .send(&app, "POST", "/api/v1/devices/pair", Some(&req))
        .await;
    let proof = phone.proof(&app, "POST", "/api/v1/devices/pair");
    secrets.push(proof.clone());
    let r = phone
        .send_with(&app, "POST", "/api/v1/devices/pair", proof, Some(&req))
        .await;
    assert_eq!(r.status, 201);
    let token = r.json::<Value>()["token"]["access_token"]
        .as_str()
        .unwrap()
        .to_owned();
    secrets.push(token.clone());
    secrets.push(b64(&common::sha256(token.as_bytes())));
    phone.token = Some(token);
    let r = phone.send(&app, "GET", "/api/v1/sync/state", None).await;
    assert_eq!(r.status, 200);
    phone.token = Some("gat_wrong-token-value-do-not-log".into());
    secrets.push("gat_wrong-token-value-do-not-log".into());
    phone.send(&app, "GET", "/api/v1/sync/state", None).await;

    // Logout.
    assert_eq!(b.post("/api/v1/auth/logout", &json!({})).await.status, 204);

    let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("login"), "logging was captured:\n{log}");
    assert!(
        log.contains("device paired"),
        "logging was captured:\n{log}"
    );
    for s in &secrets {
        assert!(s.len() >= 12, "test secret too short to search for: {s:?}");
        assert!(
            !log.contains(s.as_str()),
            "secret {s:?} found in the log:\n{log}"
        );
    }
}
